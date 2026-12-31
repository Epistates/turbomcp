//! Client support for `io.modelcontextprotocol/events`.
//!
//! [`EventsClient`] is a [`ClientExtension`]: registering it declares the
//! extension and routes every `notifications/events/*` message to the right
//! subscription. Discovery caches event descriptors so subscription-bearing
//! requests carry the `Mcp-Param-*` mirrors their schema requires.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};

use async_trait::async_trait;
use futures::Stream;
use http::{HeaderMap, StatusCode};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use turbomcp_client::{
    Client, ClientBuilder, ClientError, ClientExtension, ClientResult, Subscription,
};
use turbomcp_core::{Extensions, JsonRpcError, RequestId, meta};
use turbomcp_service::ParamHeaders;
use turbomcp_service::spi::mcp_headers::{self, HeaderParam};
use zeroize::Zeroizing;

use crate::signature::{
    SUBSCRIPTION_ID, WEBHOOK_ID, WEBHOOK_SIGNATURE, WEBHOOK_TIMESTAMP, decode_secret,
    generate_secret, verify, verify_any_slices,
};
use crate::wire::{
    ActiveParams, Arguments, ControlEnvelope, DeliveryStatus, EVENTS_LIST, EVENTS_POLL,
    EVENTS_STREAM, EVENTS_SUBSCRIBE, EVENTS_UNSUBSCRIBE, EXTENSION_ID, EmptyResult,
    EventOccurrence, EventType, HeartbeatParams, ListEventsParams, ListEventsResult,
    NOTIFICATIONS_EVENTS_ACTIVE, NOTIFICATIONS_EVENTS_ERROR, NOTIFICATIONS_EVENTS_EVENT,
    NOTIFICATIONS_EVENTS_HEARTBEAT, NOTIFICATIONS_EVENTS_LIST_CHANGED,
    NOTIFICATIONS_EVENTS_TERMINATED, PollParams, PollResult, StreamErrorParams, StreamEventsResult,
    StreamParams, SubscribeParams, SubscribeResult, UnsubscribeParams,
};

const STREAM_BUFFER: usize = 128;
const MAX_LIST_PAGES: usize = 10_000;
const DEFAULT_DEDUPE_CAPACITY: usize = 4096;
const MAX_PENDING_SECRETS: usize = 64;
const MAX_BOUND_SECRETS_PER_SUBSCRIPTION: usize = 8;
/// Default maximum inbound webhook body size (256 KiB).
pub const DEFAULT_MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;

/// The client half of the Events extension.
///
/// Clone is cheap; clones share the discovery cache, webhook receiver state,
/// and push-stream routes. Register one clone with
/// [`ClientBuilder::with_client_extension`] and keep another to issue
/// requests.
#[derive(Clone)]
pub struct EventsClient {
    inner: Arc<Inner>,
}

struct Inner {
    catalog: Mutex<Catalog>,
    streams: Mutex<HashMap<RequestId, StreamRoute>>,
    list_changed: watch::Sender<u64>,
    webhook: WebhookReceiver,
}

#[derive(Default)]
struct Catalog {
    types: HashMap<String, EventType>,
    complete: bool,
}

struct StreamRoute {
    tx: mpsc::Sender<EventStreamItem>,
    // Removing the route also cancels a request whose consumer stopped reading.
    _cancel: tokio::sync::oneshot::Sender<()>,
    dedupe: Deduplicator,
    scope: String,
    heartbeat_ms: Arc<AtomicU64>,
}

impl Default for EventsClient {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for EventsClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let catalog = self.inner.catalog.lock();
        f.debug_struct("EventsClient")
            .field("event_types", &catalog.types.len())
            .field("streams", &self.inner.streams.lock().len())
            .finish_non_exhaustive()
    }
}

impl EventsClient {
    /// A client extension with an empty discovery cache.
    #[must_use]
    pub fn new() -> Self {
        let (list_changed, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                catalog: Mutex::new(Catalog::default()),
                streams: Mutex::new(HashMap::new()),
                list_changed,
                webhook: WebhookReceiver::new(),
            }),
        }
    }

    /// Register this extension on `builder`.
    #[must_use]
    pub fn install(&self, builder: ClientBuilder) -> ClientBuilder {
        builder.with_client_extension(Arc::new(self.clone()))
    }

    /// The webhook receiver associated with this extension's subscriptions.
    #[must_use]
    pub fn webhook_receiver(&self) -> &WebhookReceiver {
        &self.inner.webhook
    }

    /// A receiver notified whenever the server announces a changed event
    /// catalog. The value is a monotonically increasing generation.
    #[must_use]
    pub fn list_changed(&self) -> watch::Receiver<u64> {
        self.inner.list_changed.subscribe()
    }

    /// Listen for `notifications/events/list_changed`
    /// (`2026-07-28`). The returned subscription also yields the raw
    /// notification as [`turbomcp_client::SubscriptionEvent::Other`]; the
    /// [`list_changed`](Self::list_changed) watch and discovery-cache
    /// invalidation are updated independently.
    ///
    /// # Errors
    /// Propagates connection, negotiation, and acknowledgement failures.
    pub async fn listen_list_changed(&self, client: &Client) -> ClientResult<Subscription> {
        let filter = turbomcp_protocol::neutral::SubscriptionFilter::new()
            .with_extension_notification("eventsListChanged", Value::Bool(true));
        client.listen(filter).await
    }

    /// Fetch one page of `events/list` and cache its descriptors.
    ///
    /// On Streamable HTTP, event types with invalid `x-mcp-header`
    /// annotations are excluded, as the transport requires.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn list_events(
        &self,
        client: &Client,
        cursor: Option<&str>,
    ) -> ClientResult<ListEventsResult> {
        let params = ListEventsParams {
            cursor: cursor.map(str::to_owned),
        };
        let mut result: ListEventsResult = self
            .request(client, EVENTS_LIST, &params, Extensions::new())
            .await?;
        if client.mirrors_param_headers() {
            result.events.retain(|event| {
                match mcp_headers::header_params_from_schema(&event.input_schema) {
                    Ok(_) => true,
                    Err(reason) => {
                        tracing::warn!(
                            event = %event.name,
                            %reason,
                            "excluding event type with invalid x-mcp-header annotation"
                        );
                        false
                    }
                }
            });
        }
        let mut catalog = self.inner.catalog.lock();
        for event in &result.events {
            catalog.types.insert(event.name.clone(), event.clone());
        }
        Ok(result)
    }

    /// Fetch every event type, following pagination to the end.
    ///
    /// # Errors
    /// Propagates request and decode failures, and refuses a server that
    /// repeats a cursor or exceeds the page/item safety limits.
    pub async fn list_all_events(&self, client: &Client) -> ClientResult<Vec<EventType>> {
        let mut events = Vec::new();
        let mut cursor = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_LIST_PAGES {
            let page = self.list_events(client, cursor.as_deref()).await?;
            events.extend(page.events);
            if events.len() > 100_000 {
                return Err(ClientError::Pagination {
                    method: EVENTS_LIST.to_owned(),
                    limit: 100_000,
                    kind: turbomcp_client::PaginationFailure::ItemLimitExceeded,
                });
            }
            match page.next_cursor {
                None => {
                    let mut catalog = self.inner.catalog.lock();
                    catalog.types = events
                        .iter()
                        .cloned()
                        .map(|event| (event.name.clone(), event))
                        .collect();
                    catalog.complete = true;
                    return Ok(events);
                }
                Some(next) if !seen.insert(next.clone()) => {
                    return Err(ClientError::Pagination {
                        method: EVENTS_LIST.to_owned(),
                        limit: MAX_LIST_PAGES,
                        kind: turbomcp_client::PaginationFailure::CursorDidNotAdvance,
                    });
                }
                Some(next) => cursor = Some(next),
            }
        }
        Err(ClientError::Pagination {
            method: EVENTS_LIST.to_owned(),
            limit: MAX_LIST_PAGES,
            kind: turbomcp_client::PaginationFailure::PageLimitExceeded,
        })
    }

    /// Poll one subscription.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn poll(&self, client: &Client, params: PollParams) -> ClientResult<PollResult> {
        let event = self.event_type(client, &params.name).await?;
        let facts = self.request_facts(client, &event, &params.arguments)?;
        self.request(client, EVENTS_POLL, &params, facts).await
    }

    /// Open one push stream.
    ///
    /// The returned [`EventStream`] owns the logical stream: dropping it
    /// cancels the request, and its cursor tracks the latest position the
    /// consumer has read. A slow consumer receives a terminal failure after
    /// 128 buffered items and can resume from that cursor.
    ///
    /// # Errors
    /// Propagates request setup failures. The request itself continues in
    /// the background; its terminal outcome arrives as
    /// [`EventStreamItem::Closed`] or [`EventStreamItem::Failed`].
    pub async fn stream(&self, client: &Client, params: StreamParams) -> ClientResult<EventStream> {
        let event = self.event_type(client, &params.name).await?;
        let facts = self.request_facts(client, &event, &params.arguments)?;
        let scope = subscription_scope(&params.name, &params.arguments);
        let request = client
            .raw_request(EVENTS_STREAM, to_params(&params)?)
            .with_facts(facts)
            .without_timeout();
        let id = request.id().clone();
        let (mut stream, cancelled) = self.register_stream(id, scope, params.cursor);
        let extension = self.clone();
        let task_id = stream.id.clone();
        let task = tokio::spawn(async move {
            let outcome = tokio::select! {
                result = request.send() => result,
                _ = cancelled => return,
            };
            let item = match outcome {
                Ok(value) => match serde_json::from_value::<StreamEventsResult>(value) {
                    Ok(result) => EventStreamItem::Closed(Some(result)),
                    Err(error) => EventStreamItem::Failed(format!(
                        "events/stream returned a malformed final result: {error}"
                    )),
                },
                Err(error) => EventStreamItem::Failed(error.to_string()),
            };
            extension.deliver(&task_id, item);
        });
        stream.task = Some(task);
        Ok(stream)
    }

    fn register_stream(
        &self,
        id: RequestId,
        scope: String,
        cursor: Option<String>,
    ) -> (EventStream, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = mpsc::channel(STREAM_BUFFER + 1);
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let heartbeat_ms = Arc::new(AtomicU64::new(0));
        self.inner.streams.lock().insert(
            id.clone(),
            StreamRoute {
                tx,
                _cancel: cancel,
                dedupe: Deduplicator::new(DEFAULT_DEDUPE_CAPACITY),
                scope: scope.clone(),
                heartbeat_ms: Arc::clone(&heartbeat_ms),
            },
        );
        let stream = EventStream {
            id,
            scope,
            cursor,
            heartbeat_ms,
            rx,
            task: None,
            extension: self.clone(),
        };
        (stream, cancelled)
    }

    /// Subscribe a webhook with a freshly generated secret.
    ///
    /// The secret is registered with this extension's
    /// [`webhook_receiver`](Self::webhook_receiver) before the request goes
    /// out, so the receiver can verify the endpoint-verification challenge.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn subscribe_webhook(
        &self,
        client: &Client,
        name: impl Into<String>,
        arguments: Arguments,
        url: impl Into<String>,
        ttl_ms: Option<Option<u64>>,
        cursor: Option<String>,
    ) -> ClientResult<WebhookSubscription> {
        let secret = generate_secret();
        self.subscribe_webhook_with_secret(client, name, arguments, url, ttl_ms, cursor, secret)
            .await
    }

    /// [`subscribe_webhook`](Self::subscribe_webhook) with a caller-provided
    /// Standard Webhooks secret.
    ///
    /// # Errors
    /// [`ClientError::InvalidArguments`] when `secret` is not a valid
    /// `whsec_` value, plus request and decode failures.
    #[allow(clippy::too_many_arguments)]
    pub async fn subscribe_webhook_with_secret(
        &self,
        client: &Client,
        name: impl Into<String>,
        arguments: Arguments,
        url: impl Into<String>,
        ttl_ms: Option<Option<u64>>,
        cursor: Option<String>,
        secret: String,
    ) -> ClientResult<WebhookSubscription> {
        if decode_secret(&secret).is_none() {
            return Err(ClientError::InvalidArguments(
                "webhook secret must be `whsec_` followed by base64 of 24 to 64 bytes".into(),
            ));
        }
        let name = name.into();
        let url = url.into();
        self.inner
            .webhook
            .add_secret(&secret)
            .map_err(|error| ClientError::InvalidArguments(error.to_string()))?;
        let params = SubscribeParams {
            name: name.clone(),
            arguments: arguments.clone(),
            delivery: crate::wire::WebhookDelivery {
                mode: "webhook".to_owned(),
                url: url.clone(),
                secret: secret.clone(),
            },
            cursor,
            max_age_ms: None,
            ttl_ms,
        };
        let result = self.subscribe(client, params).await?;
        self.inner
            .webhook
            .bind(&result.id, &secret)
            .map_err(|error| ClientError::InvalidArguments(error.to_string()))?;
        Ok(WebhookSubscription {
            id: result.id,
            refresh_before: result.refresh_before,
            cursor: result.cursor,
            truncated: result.truncated,
            delivery_status: result.delivery_status,
            name,
            arguments,
            url,
            secret,
        })
    }

    /// `events/subscribe` for a caller-built request.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn subscribe(
        &self,
        client: &Client,
        params: SubscribeParams,
    ) -> ClientResult<SubscribeResult> {
        let event = self.event_type(client, &params.name).await?;
        let facts = self.request_facts(client, &event, &params.arguments)?;
        self.request(client, EVENTS_SUBSCRIBE, &params, facts).await
    }

    /// `events/unsubscribe` for a caller-built request.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn unsubscribe(
        &self,
        client: &Client,
        params: UnsubscribeParams,
    ) -> ClientResult<EmptyResult> {
        let event = self.event_type(client, &params.name).await?;
        let facts = self.request_facts(client, &event, &params.arguments)?;
        self.request(client, EVENTS_UNSUBSCRIBE, &params, facts)
            .await
    }

    async fn event_type(&self, client: &Client, name: &str) -> ClientResult<EventType> {
        if let Some(event) = self.inner.catalog.lock().types.get(name).cloned() {
            return Ok(event);
        }
        if !self.inner.catalog.lock().complete {
            self.list_all_events(client).await?;
        }
        self.inner
            .catalog
            .lock()
            .types
            .get(name)
            .cloned()
            .ok_or_else(|| ClientError::Protocol(format!("unknown event type `{name}`")))
    }

    fn request_facts(
        &self,
        client: &Client,
        event: &EventType,
        arguments: &Arguments,
    ) -> ClientResult<Extensions> {
        let mut facts = Extensions::new();
        if !client.mirrors_param_headers() {
            return Ok(facts);
        }
        let params = header_params(event)?;
        let mut mirrors = BTreeMap::new();
        for param in params {
            if let Some(rendered) =
                header_value(arguments, &param).and_then(mcp_headers::render_argument)
            {
                mirrors.insert(param.header, mcp_headers::encode_value(&rendered));
            }
        }
        if !mirrors.is_empty() {
            facts.insert(ParamHeaders(mirrors));
        }
        Ok(facts)
    }

    async fn request<T: DeserializeOwned>(
        &self,
        client: &Client,
        method: &str,
        params: &impl Serialize,
        facts: Extensions,
    ) -> ClientResult<T> {
        let value = client
            .raw_request(method, to_params(params)?)
            .with_facts(facts)
            .send()
            .await?;
        serde_json::from_value(value).map_err(|error| {
            ClientError::Protocol(format!("{method} returned a malformed result: {error}"))
        })
    }
}

#[async_trait]
impl ClientExtension for EventsClient {
    fn id(&self) -> &str {
        EXTENSION_ID
    }

    fn notifications(&self) -> &[&str] {
        &[
            NOTIFICATIONS_EVENTS_LIST_CHANGED,
            NOTIFICATIONS_EVENTS_ACTIVE,
            NOTIFICATIONS_EVENTS_EVENT,
            NOTIFICATIONS_EVENTS_ERROR,
            NOTIFICATIONS_EVENTS_HEARTBEAT,
            NOTIFICATIONS_EVENTS_TERMINATED,
        ]
    }

    async fn on_notification(&self, method: &str, params: Option<Value>) {
        if method == NOTIFICATIONS_EVENTS_LIST_CHANGED {
            // The catalog is now stale: force the next lookup to rediscover
            // it rather than serving removed or outdated descriptors.
            let mut catalog = self.inner.catalog.lock();
            catalog.types.clear();
            catalog.complete = false;
            drop(catalog);
            self.inner.list_changed.send_modify(|generation| {
                *generation = generation.wrapping_add(1);
            });
            return;
        }
        let Some(params) = params else {
            return;
        };
        let Some(id) = params
            .get("_meta")
            .and_then(|meta| meta.get(meta::keys::SUBSCRIPTION_ID))
            .cloned()
            .and_then(|id| serde_json::from_value::<RequestId>(id).ok())
        else {
            return;
        };
        let item = match method {
            NOTIFICATIONS_EVENTS_ACTIVE => serde_json::from_value(params)
                .ok()
                .map(EventStreamItem::Active),
            NOTIFICATIONS_EVENTS_EVENT => serde_json::from_value(params)
                .ok()
                .map(EventStreamItem::Event),
            NOTIFICATIONS_EVENTS_HEARTBEAT => serde_json::from_value(params)
                .ok()
                .map(EventStreamItem::Heartbeat),
            NOTIFICATIONS_EVENTS_ERROR => serde_json::from_value::<StreamErrorParams>(params)
                .ok()
                .map(|error| EventStreamItem::Error(error.error)),
            NOTIFICATIONS_EVENTS_TERMINATED => {
                Some(match serde_json::from_value::<StreamErrorParams>(params) {
                    Ok(error) => EventStreamItem::Terminated(error.error),
                    Err(_) => EventStreamItem::Failed("malformed termination notification".into()),
                })
            }
            _ => None,
        };
        if let Some(item) = item {
            self.deliver(&id, item);
        }
    }
}

impl EventsClient {
    fn deliver(&self, id: &RequestId, item: EventStreamItem) {
        // Serialize producers so the last slot is always available for a
        // terminal outcome. Never block unrelated streams on a slow reader.
        let mut routes = self.inner.streams.lock();
        let Some(route) = routes.get(id) else { return };
        match &item {
            EventStreamItem::Event(event)
                if !event.event_id.is_empty()
                    && route.dedupe.is_duplicate(&route.scope, &event.event_id) =>
            {
                return;
            }
            EventStreamItem::Active(active) => route
                .heartbeat_ms
                .store(active.heartbeat_ms, Ordering::Release),
            _ => {}
        }
        // The final RPC response can race a notification already queued
        // by the connection. Keep the route for that notification until
        // explicit termination, overflow or drop.
        if matches!(item, EventStreamItem::Terminated(_)) {
            let _ = route.tx.try_send(item);
        } else if route.tx.capacity() == 1 {
            let _ = route.tx.try_send(EventStreamItem::Failed(
                "event stream buffer full; resume from the last delivered cursor".into(),
            ));
        } else if route.tx.try_send(item).is_ok() {
            return;
        }
        routes.remove(id);
    }
}

fn to_params(value: &impl Serialize) -> ClientResult<Map<String, Value>> {
    match serde_json::to_value(value).map_err(|error| ClientError::Decode(error.to_string()))? {
        Value::Object(map) => Ok(map),
        _ => Err(ClientError::Decode(
            "request params did not serialize to an object".into(),
        )),
    }
}

fn header_params(event: &EventType) -> ClientResult<Vec<HeaderParam>> {
    mcp_headers::header_params_from_schema(&event.input_schema).map_err(|reason| {
        ClientError::Protocol(format!(
            "event type `{}` has an invalid x-mcp-header annotation: {reason}",
            event.name
        ))
    })
}

fn header_value<'a>(arguments: &'a Arguments, param: &HeaderParam) -> Option<&'a Value> {
    let mut segments = param.path.iter();
    let first = segments.next()?;
    let mut value = arguments.get(first)?;
    for segment in segments {
        value = value.get(segment)?;
    }
    Some(value)
}

fn subscription_scope(name: &str, arguments: &Arguments) -> String {
    let canonical = serde_json_canonicalizer::to_vec(&Value::Object(arguments.clone()))
        .unwrap_or_else(|_| Value::Object(arguments.clone()).to_string().into_bytes());
    format!("{name}:{}", String::from_utf8_lossy(&canonical))
}

/// One message from an `events/stream` subscription.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum EventStreamItem {
    /// The subscription is active (or replay was truncated).
    Active(ActiveParams),
    /// An occurrence.
    Event(EventOccurrence),
    /// The server's periodic cursor/liveness signal.
    Heartbeat(HeartbeatParams),
    /// A recoverable per-occurrence failure; the stream stays open.
    Error(JsonRpcError),
    /// The subscription ended; the stream will close.
    Terminated(JsonRpcError),
    /// The server closed the request stream.
    Closed(Option<StreamEventsResult>),
    /// The request failed before a final result.
    Failed(String),
}

/// A live push subscription.
///
/// Dropping it aborts the underlying request, which cancels the server's
/// subscription. Use [`cursor`](Self::cursor) to resume after reconnecting.
pub struct EventStream {
    id: RequestId,
    scope: String,
    cursor: Option<String>,
    heartbeat_ms: Arc<AtomicU64>,
    rx: mpsc::Receiver<EventStreamItem>,
    task: Option<JoinHandle<()>>,
    extension: EventsClient,
}

impl core::fmt::Debug for EventStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EventStream")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("cursor", &self.cursor())
            .field("heartbeat_ms", &self.heartbeat_ms())
            .finish_non_exhaustive()
    }
}

impl EventStream {
    /// The `events/stream` request id, which is also the subscription id.
    #[must_use]
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// The cursor of the last position delivered to this consumer.
    #[must_use]
    pub fn cursor(&self) -> Option<String> {
        self.cursor.clone()
    }

    /// The heartbeat interval the server granted, once known.
    #[must_use]
    pub fn heartbeat_ms(&self) -> u64 {
        self.heartbeat_ms.load(Ordering::Acquire)
    }

    /// Receive the next stream item.
    pub async fn next(&mut self) -> Option<EventStreamItem> {
        futures::StreamExt::next(self).await
    }
}

impl Stream for EventStream {
    type Item = EventStreamItem;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let stream = self.get_mut();
        let item = std::task::ready!(stream.rx.poll_recv(cx));
        // A missing cursor explicitly clears an earlier position.
        match &item {
            Some(EventStreamItem::Active(active)) => stream.cursor.clone_from(&active.cursor),
            Some(EventStreamItem::Event(event)) => stream.cursor.clone_from(&event.cursor),
            Some(EventStreamItem::Heartbeat(heartbeat)) => {
                stream.cursor.clone_from(&heartbeat.cursor)
            }
            _ => {}
        }
        Poll::Ready(item)
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        // A final response alone leaves the route open for queued notifications.
        self.extension.inner.streams.lock().remove(&self.id);
    }
}

/// A webhook subscription created by
/// [`EventsClient::subscribe_webhook`].
#[derive(Clone)]
pub struct WebhookSubscription {
    /// Server-derived routing handle.
    pub id: String,
    /// Authoritative expiry, or `None` for no expiry.
    pub refresh_before: Option<String>,
    /// Safe-to-persist delivery watermark.
    pub cursor: Option<String>,
    /// Whether delivery began after the supplied cursor.
    pub truncated: bool,
    /// Delivery health, when the server reports it.
    pub delivery_status: Option<DeliveryStatus>,
    /// Event type name.
    pub name: String,
    /// Subscription arguments.
    pub arguments: Arguments,
    /// Callback URL.
    pub url: String,
    /// Standard Webhooks secret supplied to the server.
    pub secret: String,
}

impl core::fmt::Debug for WebhookSubscription {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebhookSubscription")
            .field("id", &self.id)
            .field("refresh_before", &self.refresh_before)
            .field("cursor", &self.cursor)
            .field("truncated", &self.truncated)
            .field("delivery_status", &self.delivery_status)
            .field("name", &self.name)
            .field("url", &self.url)
            .field("secret", &"[redacted]")
            .finish_non_exhaustive()
    }
}

impl WebhookSubscription {
    /// Refresh this subscription's TTL and replace its signing secret with a
    /// freshly generated one.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn refresh(
        &self,
        events: &EventsClient,
        client: &Client,
        ttl_ms: Option<Option<u64>>,
    ) -> ClientResult<Self> {
        // Prefer the newest watermark the receiver observed; the value on
        // this handle may predate deliveries that already arrived. An
        // observed explicit null is authoritative and must not fall back to
        // the stale cursor this handle was created with.
        let cursor = match events.webhook_receiver().cursor_state(&self.id) {
            Some(cursor) => cursor,
            None => self.cursor.clone(),
        };
        events
            .subscribe_webhook(
                client,
                self.name.clone(),
                self.arguments.clone(),
                self.url.clone(),
                ttl_ms,
                cursor,
            )
            .await
    }

    /// Remove this subscription immediately.
    ///
    /// # Errors
    /// Propagates request and decode failures.
    pub async fn unsubscribe(
        &self,
        events: &EventsClient,
        client: &Client,
    ) -> ClientResult<EmptyResult> {
        events
            .unsubscribe(
                client,
                UnsubscribeParams {
                    name: self.name.clone(),
                    arguments: self.arguments.clone(),
                    delivery: crate::wire::UnsubscribeDelivery {
                        url: self.url.clone(),
                    },
                },
            )
            .await
    }
}

/// A bounded, subscription-scoped event-id deduplicator.
#[derive(Debug)]
pub struct Deduplicator {
    capacity: usize,
    inner: Mutex<DeduplicatorInner>,
}

#[derive(Debug, Default)]
struct DeduplicatorInner {
    scopes: HashMap<String, Seen>,
    order: VecDeque<String>,
}

#[derive(Debug, Default)]
struct Seen {
    order: VecDeque<String>,
    ids: HashSet<String>,
}

impl Deduplicator {
    /// Keep at most `capacity` ids per subscription scope.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(DeduplicatorInner::default()),
        }
    }

    /// Record `id` in `scope`; returns `true` when it was already present.
    pub fn is_duplicate(&self, scope: &str, id: &str) -> bool {
        let mut inner = self.inner.lock();
        if !inner.scopes.contains_key(scope) {
            inner.order.push_back(scope.to_owned());
            while inner.order.len() > 1024 {
                if let Some(oldest) = inner.order.pop_front() {
                    inner.scopes.remove(&oldest);
                }
            }
        }
        let seen = inner.scopes.entry(scope.to_owned()).or_default();
        if seen.ids.contains(id) {
            return true;
        }
        seen.ids.insert(id.to_owned());
        seen.order.push_back(id.to_owned());
        while seen.order.len() > self.capacity {
            if let Some(oldest) = seen.order.pop_front() {
                seen.ids.remove(&oldest);
            }
        }
        false
    }

    /// Forget every id in every scope.
    pub fn clear(&self) {
        let mut inner = self.inner.lock();
        inner.scopes.clear();
        inner.order.clear();
    }
}

impl Default for Deduplicator {
    fn default() -> Self {
        Self::new(DEFAULT_DEDUPE_CAPACITY)
    }
}

/// Why a receiver could not register a secret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WebhookReceiverError {
    /// The secret is not `whsec_` + base64 of 24–64 bytes.
    #[error("invalid Standard Webhooks secret")]
    InvalidSecret,
}

/// An inbound webhook request.
#[derive(Clone, Copy, Debug)]
pub struct WebhookRequest<'a> {
    /// HTTP request headers.
    pub headers: &'a HeaderMap,
    /// Raw body bytes, exactly as received.
    pub body: &'a [u8],
}

impl<'a> WebhookRequest<'a> {
    /// Borrow a request's headers and body.
    #[must_use]
    pub fn new(headers: &'a HeaderMap, body: &'a [u8]) -> Self {
        Self { headers, body }
    }
}

/// What a receiver should do with an accepted webhook.
#[derive(Clone, Debug)]
pub struct WebhookResponse {
    /// HTTP status to return.
    pub status: u16,
    /// JSON response body, when one is required (the verification echo).
    pub body: Option<Value>,
    /// An accepted event to forward to the consuming client.
    pub event: Option<EventOccurrence>,
    /// An accepted `gap` or `terminated` control envelope.
    pub control: Option<ControlEnvelope>,
    /// A retry whose `webhook-id` was already seen; no forwarding needed.
    pub duplicate: bool,
}

impl WebhookResponse {
    fn status(status: StatusCode) -> Self {
        Self {
            status: status.as_u16(),
            body: None,
            event: None,
            control: None,
            duplicate: false,
        }
    }

    /// Whether the caller should return a `2xx`.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Verifies and classifies inbound Events webhooks.
///
/// The HTTP server stays the caller's responsibility. Feed it the raw
/// headers and body, return the supplied status/body, and forward `event` or
/// `control` only when present. Secrets are registered before subscribing so
/// the first verification challenge is already verifiable.
#[derive(Clone, Debug)]
pub struct WebhookReceiver {
    inner: Arc<ReceiverInner>,
}

#[derive(Debug)]
struct ReceiverInner {
    secrets: Mutex<ReceiverSecrets>,
    cursors: Mutex<HashMap<String, Option<String>>>,
    seen: Deduplicator,
    tolerance_secs: AtomicI64,
    max_body_bytes: AtomicUsize,
}

#[derive(Default)]
struct ReceiverSecrets {
    pending: Vec<Zeroizing<Vec<u8>>>,
    bound: HashMap<String, Vec<Zeroizing<Vec<u8>>>>,
}

impl core::fmt::Debug for ReceiverSecrets {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReceiverSecrets")
            .field("pending", &self.pending.len())
            .field("bound", &self.bound.len())
            .finish()
    }
}

impl Default for WebhookReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl WebhookReceiver {
    /// A receiver with a five-minute timestamp tolerance and 256 KiB max body
    /// size.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ReceiverInner {
                secrets: Mutex::new(ReceiverSecrets::default()),
                cursors: Mutex::new(HashMap::new()),
                seen: Deduplicator::default(),
                tolerance_secs: AtomicI64::new(300),
                max_body_bytes: AtomicUsize::new(DEFAULT_MAX_WEBHOOK_BODY_BYTES),
            }),
        }
    }

    /// Set the accepted timestamp skew, in seconds (default 300).
    #[must_use]
    pub fn with_tolerance(self, tolerance_secs: i64) -> Self {
        self.inner
            .tolerance_secs
            .store(tolerance_secs.max(1), Ordering::Release);
        self
    }

    /// Set the maximum accepted webhook body size in bytes (default 256 KiB).
    /// Larger bodies are rejected with `413 Payload Too Large` before
    /// signature verification or JSON parsing.
    #[must_use]
    pub fn with_max_body_bytes(self, max_body_bytes: usize) -> Self {
        self.inner
            .max_body_bytes
            .store(max_body_bytes.max(1), Ordering::Release);
        self
    }

    /// Register a secret that has been (or is about to be) used to subscribe.
    ///
    /// It is first held as a pending secret, so a verification challenge that
    /// arrives before the subscribe response can still be verified. A
    /// successful challenge binds it to the `X-MCP-Subscription-Id`.
    ///
    /// # Errors
    /// [`WebhookReceiverError::InvalidSecret`] for malformed secrets.
    pub fn add_secret(&self, secret: &str) -> Result<(), WebhookReceiverError> {
        let bytes =
            Zeroizing::new(decode_secret(secret).ok_or(WebhookReceiverError::InvalidSecret)?);
        let mut secrets = self.inner.secrets.lock();
        if !secrets.pending.contains(&bytes) {
            if secrets.pending.len() >= MAX_PENDING_SECRETS {
                secrets.pending.remove(0);
            }
            secrets.pending.push(bytes);
        }
        Ok(())
    }

    /// Bind a secret to a subscription id returned by `events/subscribe`.
    ///
    /// # Errors
    /// [`WebhookReceiverError::InvalidSecret`] for malformed secrets.
    pub fn bind(&self, id: &str, secret: &str) -> Result<(), WebhookReceiverError> {
        let bytes =
            Zeroizing::new(decode_secret(secret).ok_or(WebhookReceiverError::InvalidSecret)?);
        let mut secrets = self.inner.secrets.lock();
        secrets.pending.retain(|pending| pending != &bytes);
        let bound = secrets.bound.entry(id.to_owned()).or_default();
        if !bound.contains(&bytes) {
            if bound.len() >= MAX_BOUND_SECRETS_PER_SUBSCRIPTION {
                bound.remove(0);
            }
            bound.push(bytes);
        }
        Ok(())
    }

    /// Forget a subscription id and its secrets.
    pub fn remove(&self, id: &str) {
        self.inner.secrets.lock().bound.remove(id);
        self.inner.cursors.lock().remove(id);
    }

    /// The newest safe-to-persist cursor observed for `id`.
    #[must_use]
    pub fn cursor(&self, id: &str) -> Option<String> {
        self.cursor_state(id).flatten()
    }

    /// Distinguish "nothing observed" from "observed an explicit null".
    fn cursor_state(&self, id: &str) -> Option<Option<String>> {
        self.inner.cursors.lock().get(id).cloned()
    }

    /// Verify and classify one webhook request.
    #[must_use]
    pub fn handle_webhook(&self, headers: &HeaderMap, body: &[u8]) -> WebhookResponse {
        if body.len() > self.inner.max_body_bytes.load(Ordering::Acquire) {
            return WebhookResponse::status(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let Some(id) = header(headers, WEBHOOK_ID) else {
            return WebhookResponse::status(StatusCode::BAD_REQUEST);
        };
        let Some(timestamp) =
            header(headers, WEBHOOK_TIMESTAMP).and_then(|value| value.parse::<i64>().ok())
        else {
            return WebhookResponse::status(StatusCode::BAD_REQUEST);
        };
        let Some(signature) = header(headers, WEBHOOK_SIGNATURE) else {
            return WebhookResponse::status(StatusCode::BAD_REQUEST);
        };
        let Some(subscription_id) = header(headers, SUBSCRIPTION_ID) else {
            return WebhookResponse::status(StatusCode::BAD_REQUEST);
        };
        let tolerance = self.inner.tolerance_secs.load(Ordering::Acquire);
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        if !crate::signature::timestamp_within_tolerance(now, timestamp, tolerance) {
            return WebhookResponse::status(StatusCode::UNAUTHORIZED);
        }

        // Authenticate against bound secrets first, then pending secrets,
        // BEFORE parsing `body` as JSON so unauthenticated payloads never reach
        // `serde_json`.
        let (known, bound_candidates) = {
            let secrets = self.inner.secrets.lock();
            match secrets.bound.get(subscription_id) {
                Some(bound) => (true, bound.clone()),
                None => (false, Vec::new()),
            }
        };
        let authenticated_by_bound = known
            && verify_any_slices(
                &bound_candidates,
                id,
                timestamp,
                body,
                signature,
                now,
                tolerance,
            );
        let control = if authenticated_by_bound {
            serde_json::from_slice::<ControlEnvelope>(body).ok()
        } else {
            let pending = self.inner.secrets.lock().pending.clone();
            let matched_pending = pending
                .into_iter()
                .find(|secret| verify(secret, id, timestamp, body, signature, now, tolerance));
            let Some(secret) = matched_pending else {
                return WebhookResponse::status(StatusCode::UNAUTHORIZED);
            };
            // Signature matched a registered pending secret; now safe to parse.
            let control = serde_json::from_slice::<ControlEnvelope>(body).ok();
            let Some(ControlEnvelope::Verification { challenge }) = control else {
                return if known {
                    WebhookResponse::status(StatusCode::UNAUTHORIZED)
                } else {
                    // Signed with our pending secret, so the subscribe response
                    // may not have reached this endpoint yet. Return a
                    // retryable status so the delivery is not burned.
                    WebhookResponse::status(StatusCode::SERVICE_UNAVAILABLE)
                };
            };
            if self.inner.seen.is_duplicate("challenge", &challenge) {
                return WebhookResponse::status(StatusCode::UNAUTHORIZED);
            }
            {
                let mut secrets = self.inner.secrets.lock();
                secrets.pending.retain(|pending| pending != &secret);
                let bound = secrets.bound.entry(subscription_id.to_owned()).or_default();
                if !bound.contains(&secret) {
                    if bound.len() >= MAX_BOUND_SECRETS_PER_SUBSCRIPTION {
                        bound.remove(0);
                    }
                    bound.push(secret);
                }
            }
            return WebhookResponse {
                body: Some(json!({ "challenge": challenge })),
                ..WebhookResponse::status(StatusCode::OK)
            };
        };
        if let Some(control) = control {
            return match control {
                ControlEnvelope::Verification { challenge } => {
                    if self.inner.seen.is_duplicate("challenge", &challenge) {
                        return WebhookResponse::status(StatusCode::UNAUTHORIZED);
                    }
                    WebhookResponse {
                        body: Some(json!({ "challenge": challenge })),
                        ..WebhookResponse::status(StatusCode::OK)
                    }
                }
                other => {
                    if self.inner.seen.is_duplicate("webhook-id", id) {
                        return WebhookResponse {
                            duplicate: true,
                            ..WebhookResponse::status(StatusCode::OK)
                        };
                    }
                    match &other {
                        ControlEnvelope::Gap { cursor } => {
                            self.inner
                                .cursors
                                .lock()
                                .insert(subscription_id.to_owned(), Some(cursor.clone()));
                        }
                        ControlEnvelope::Terminated { .. } => {
                            self.inner.secrets.lock().bound.remove(subscription_id);
                            self.inner.cursors.lock().remove(subscription_id);
                        }
                        ControlEnvelope::Verification { .. } => {}
                    }
                    WebhookResponse {
                        control: Some(other),
                        ..WebhookResponse::status(StatusCode::OK)
                    }
                }
            };
        }
        if self.inner.seen.is_duplicate("webhook-id", id) {
            return WebhookResponse {
                duplicate: true,
                ..WebhookResponse::status(StatusCode::OK)
            };
        }
        match serde_json::from_slice::<EventOccurrence>(body) {
            Ok(event) => {
                self.inner
                    .cursors
                    .lock()
                    .insert(subscription_id.to_owned(), event.cursor.clone());
                WebhookResponse {
                    event: Some(event),
                    ..WebhookResponse::status(StatusCode::OK)
                }
            }
            Err(_) => WebhookResponse::status(StatusCode::BAD_REQUEST),
        }
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Register `events` on `builder`.
#[must_use]
pub fn declare(builder: ClientBuilder, events: &EventsClient) -> ClientBuilder {
    events.install(builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signature::sign;

    fn now() -> i64 {
        time::OffsetDateTime::now_utc().unix_timestamp()
    }

    fn signed_headers(
        secret: &str,
        id: &str,
        timestamp: i64,
        body: &[u8],
        subscription_id: &str,
    ) -> HeaderMap {
        let secret = decode_secret(secret).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(WEBHOOK_ID, id.parse().unwrap());
        headers.insert(WEBHOOK_TIMESTAMP, timestamp.to_string().parse().unwrap());
        headers.insert(
            WEBHOOK_SIGNATURE,
            sign(&secret, id, timestamp, body).parse().unwrap(),
        );
        headers.insert(SUBSCRIPTION_ID, subscription_id.parse().unwrap());
        headers
    }

    fn event_body(cursor: &str) -> Vec<u8> {
        event_body_with_cursor(Some(cursor))
    }

    fn event_body_with_cursor(cursor: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "eventId": "evt_1",
            "name": "x",
            "timestamp": "2026-01-01T00:00:00Z",
            "data": {},
            "cursor": cursor,
        }))
        .unwrap()
    }

    fn verification_body(challenge: &str) -> Vec<u8> {
        serde_json::to_vec(&ControlEnvelope::Verification {
            challenge: challenge.to_owned(),
        })
        .unwrap()
    }

    #[test]
    fn verification_uses_pending_secrets_and_binds_only_that_subscription() {
        let receiver = WebhookReceiver::new();
        let pending = generate_secret();
        let other = generate_secret();
        receiver.add_secret(&pending).unwrap();
        receiver.bind("sub-other", &other).unwrap();

        let body = verification_body("nonce-1");
        let timestamp = now();
        let headers = signed_headers(&other, "msg_v1", timestamp, &body, "sub-a");
        assert_eq!(
            receiver.handle_webhook(&headers, &body).status,
            StatusCode::UNAUTHORIZED.as_u16()
        );

        let headers = signed_headers(&pending, "msg_v2", timestamp, &body, "sub-a");
        let response = receiver.handle_webhook(&headers, &body);
        assert!(response.is_success());
        assert_eq!(response.body.unwrap()["challenge"], "nonce-1");

        let body = event_body("cursor-1");
        let headers = signed_headers(&pending, "msg_e1", timestamp, &body, "sub-a");
        let response = receiver.handle_webhook(&headers, &body);
        assert!(response.is_success());
        assert!(response.event.is_some());
        assert_eq!(receiver.cursor("sub-a").as_deref(), Some("cursor-1"));
    }

    #[test]
    fn unknown_subscription_ids_are_retryable_for_events() {
        let receiver = WebhookReceiver::new();
        let secret = generate_secret();
        receiver.add_secret(&secret).unwrap();
        let body = event_body("cursor-1");
        let headers = signed_headers(&secret, "msg_e1", now(), &body, "sub-missing");
        let response = receiver.handle_webhook(&headers, &body);
        assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE.as_u16());
        assert!(response.event.is_none());
    }

    #[test]
    fn tolerance_changes_preserve_bound_secrets() {
        let receiver = WebhookReceiver::new();
        let secret = generate_secret();
        receiver.add_secret(&secret).unwrap();
        receiver.bind("sub-a", &secret).unwrap();

        let _clone = receiver.clone().with_tolerance(60);
        let body = event_body("cursor-1");
        let stale = signed_headers(&secret, "msg_stale", now() - 120, &body, "sub-a");
        assert_eq!(
            receiver.handle_webhook(&stale, &body).status,
            StatusCode::UNAUTHORIZED.as_u16()
        );

        let fresh = signed_headers(&secret, "msg_fresh", now(), &body, "sub-a");
        assert!(receiver.handle_webhook(&fresh, &body).is_success());
    }

    #[test]
    fn pending_secrets_are_bounded() {
        let receiver = WebhookReceiver::new();
        for _ in 0..(MAX_PENDING_SECRETS + 16) {
            receiver.add_secret(&generate_secret()).unwrap();
        }
        assert_eq!(
            receiver.inner.secrets.lock().pending.len(),
            MAX_PENDING_SECRETS
        );
    }

    #[test]
    fn duplicate_event_deliveries_are_acknowledged_without_forwarding() {
        let receiver = WebhookReceiver::new();
        let secret = generate_secret();
        receiver.add_secret(&secret).unwrap();
        receiver.bind("sub-a", &secret).unwrap();
        let body = event_body("cursor-1");
        let headers = signed_headers(&secret, "msg_e1", now(), &body, "sub-a");

        let first = receiver.handle_webhook(&headers, &body);
        assert!(first.event.is_some());
        assert!(!first.duplicate);

        let second = receiver.handle_webhook(&headers, &body);
        assert!(second.is_success());
        assert!(second.duplicate);
        assert!(second.event.is_none());
    }

    #[tokio::test]
    async fn list_changed_invalidates_the_cached_event_catalog() {
        let events = EventsClient::new();
        {
            let mut catalog = events.inner.catalog.lock();
            catalog.types.insert(
                "x".to_owned(),
                EventType::new(
                    "x",
                    "test",
                    json!({"type": "object"}),
                    json!({"type": "object"}),
                ),
            );
            catalog.complete = true;
        }
        let mut generation = events.list_changed();

        events
            .on_notification(NOTIFICATIONS_EVENTS_LIST_CHANGED, None)
            .await;

        let catalog = events.inner.catalog.lock();
        assert!(catalog.types.is_empty());
        assert!(!catalog.complete);
        assert!(generation.has_changed().unwrap());
        assert_eq!(*generation.borrow_and_update(), 1);
    }

    #[test]
    fn explicit_null_event_cursors_clear_the_resume_position() {
        let receiver = WebhookReceiver::new();
        let secret = generate_secret();
        receiver.add_secret(&secret).unwrap();
        receiver.bind("sub-a", &secret).unwrap();

        let body = event_body("cursor-1");
        let headers = signed_headers(&secret, "msg_e1", now(), &body, "sub-a");
        assert!(receiver.handle_webhook(&headers, &body).is_success());
        assert_eq!(receiver.cursor("sub-a").as_deref(), Some("cursor-1"));

        let body = event_body_with_cursor(None);
        let headers = signed_headers(&secret, "msg_e2", now(), &body, "sub-a");
        let response = receiver.handle_webhook(&headers, &body);
        assert!(response.is_success());
        assert_eq!(response.event.unwrap().cursor, None);
        assert_eq!(receiver.cursor("sub-a"), None);
        assert_eq!(receiver.cursor_state("sub-a"), Some(None));
    }

    fn test_stream() -> (EventStream, tokio::sync::oneshot::Receiver<()>) {
        EventsClient::new().register_stream(
            RequestId::String("req-1".to_owned()),
            "x:{}".to_owned(),
            Some("cursor-1".to_owned()),
        )
    }

    #[test]
    fn dropping_an_event_stream_removes_its_notification_route() {
        let (stream, _cancelled) = test_stream();
        let events = stream.extension.clone();
        let id = stream.id.clone();
        drop(stream);
        assert!(!events.inner.streams.lock().contains_key(&id));
    }

    #[tokio::test]
    async fn final_response_does_not_discard_a_queued_notification() {
        let (mut stream, _cancelled) = test_stream();
        stream
            .extension
            .deliver(stream.id(), EventStreamItem::Closed(None));
        stream.extension.deliver(
            stream.id(),
            EventStreamItem::Heartbeat(HeartbeatParams {
                cursor: None,
                meta: Map::new(),
            }),
        );
        assert!(matches!(
            stream.next().await,
            Some(EventStreamItem::Closed(_))
        ));
        assert!(matches!(
            stream.next().await,
            Some(EventStreamItem::Heartbeat(_))
        ));
        assert_eq!(stream.cursor(), None);
    }

    #[tokio::test]
    async fn slow_reader_gets_a_resumable_failure_after_buffered_items() {
        let (mut stream, mut cancelled) = test_stream();
        for i in 0..=STREAM_BUFFER {
            stream.extension.deliver(
                stream.id(),
                EventStreamItem::Heartbeat(HeartbeatParams {
                    cursor: (i != 0).then(|| i.to_string()),
                    meta: Map::new(),
                }),
            );
        }
        assert!(
            !stream
                .extension
                .inner
                .streams
                .lock()
                .contains_key(stream.id())
        );
        assert_eq!(
            cancelled.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        assert_eq!(stream.cursor().as_deref(), Some("cursor-1"));
        for i in 0..STREAM_BUFFER {
            assert!(matches!(
                stream.next().await,
                Some(EventStreamItem::Heartbeat(_))
            ));
            assert_eq!(stream.cursor(), (i != 0).then(|| i.to_string()));
        }
        assert!(matches!(
            futures::StreamExt::next(&mut stream).await,
            Some(EventStreamItem::Failed(_))
        ));
        assert!(stream.next().await.is_none());
        assert_eq!(stream.cursor(), Some((STREAM_BUFFER - 1).to_string()));
    }

    #[test]
    fn overflow_webhook_timestamp_returns_unauthorized_without_panicking() {
        let receiver = WebhookReceiver::new();
        let secret = generate_secret();
        receiver.add_secret(&secret).unwrap();
        receiver.bind("sub-a", &secret).unwrap();
        let body = event_body("cursor-1");
        let headers = signed_headers(&secret, "msg_e1", i64::MIN, &body, "sub-a");
        assert_eq!(
            receiver.handle_webhook(&headers, &body).status,
            StatusCode::UNAUTHORIZED.as_u16()
        );
    }

    #[test]
    fn forged_event_for_bound_subscription_is_unauthorized_even_with_malformed_body() {
        let receiver = WebhookReceiver::new();
        let secret = generate_secret();
        let wrong = generate_secret();
        receiver.add_secret(&secret).unwrap();
        receiver.bind("sub-a", &secret).unwrap();
        let body = b"{not valid json";
        let headers = signed_headers(&wrong, "msg_e1", now(), body, "sub-a");
        assert_eq!(
            receiver.handle_webhook(&headers, body).status,
            StatusCode::UNAUTHORIZED.as_u16()
        );
    }

    #[test]
    fn deduplicator_clear_resets_scopes_and_order_atomically() {
        let dedupe = Deduplicator::new(4);
        assert!(!dedupe.is_duplicate("scope-a", "evt-1"));
        assert!(dedupe.is_duplicate("scope-a", "evt-1"));
        dedupe.clear();
        assert!(!dedupe.is_duplicate("scope-a", "evt-1"));
        let inner = dedupe.inner.lock();
        assert_eq!(inner.scopes.len(), 1);
        assert_eq!(inner.order.len(), 1);
    }

    #[test]
    fn oversized_webhook_body_is_rejected_with_413_before_auth_or_parse() {
        let receiver = WebhookReceiver::new().with_max_body_bytes(64);
        let secret = generate_secret();
        receiver.bind("sub-a", &secret).unwrap();
        let big_body = vec![b'x'; 65];
        let headers = signed_headers(&secret, "msg_big", now(), &big_body, "sub-a");
        assert_eq!(
            receiver.handle_webhook(&headers, &big_body).status,
            StatusCode::PAYLOAD_TOO_LARGE.as_u16()
        );
    }

    #[test]
    fn unauthenticated_unknown_subscription_returns_401_without_parsing_body() {
        let receiver = WebhookReceiver::new();
        let wrong = generate_secret();
        // Deeply malformed non-JSON body with an unknown subscription ID and
        // unrecognised secret must return 401 (never 503, never parsed).
        let body = b"{{{{not-json-at-all";
        let headers = signed_headers(&wrong, "msg_u1", now(), body, "sub-unknown");
        assert_eq!(
            receiver.handle_webhook(&headers, body).status,
            StatusCode::UNAUTHORIZED.as_u16()
        );
    }
}
