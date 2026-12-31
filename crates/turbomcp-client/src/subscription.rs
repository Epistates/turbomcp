//! [`Subscription`]: one `subscriptions/listen` stream (`2026-07-28`).
//!
//! A subscription is identified by the JSON-RPC id of the `subscriptions/listen`
//! request that opened it, and every notification on it carries that id in
//! `_meta`. The connection demultiplexes on it, so each handle sees only its own
//! notifications ("on stdio ... clients MUST use this field to correlate
//! notifications with their originating subscription").
//!
//! It ends one of three ways, and the handle says which: the server closes it
//! gracefully (its response to the listen request), the connection drops (no
//! such response: "the client MAY treat [it] as a trigger to reconnect"), or
//! the client cancels it, which dropping the handle does too.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use std::task::{Context, Poll};

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use turbomcp_core::{JsonRpcNotification, RequestId, meta};
use turbomcp_protocol::methods::notification;
use turbomcp_protocol::neutral;

use crate::connection::Connection;

/// How many notifications one subscription may hold unread. Past it one is
/// dropped with a warning; the connection is never closed for it.
const SUBSCRIPTION_QUEUE: usize = 1024;

/// One notification on a [`Subscription`].
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SubscriptionEvent {
    /// `notifications/tools/list_changed`.
    ToolsListChanged,
    /// `notifications/prompts/list_changed`.
    PromptsListChanged,
    /// `notifications/resources/list_changed`.
    ResourcesListChanged,
    /// `notifications/resources/updated` for a watched resource.
    #[non_exhaustive]
    ResourceUpdated {
        /// The resource that changed.
        uri: String,
    },
    /// The handle fell this many notifications behind and they were dropped
    /// (the queue holds 1,024). A missed `*_list_changed` or
    /// `resources/updated` would leave the application's view stale with
    /// nothing to say so: refresh everything this subscription watches.
    #[non_exhaustive]
    Lagged {
        /// How many were dropped since the last event.
        missed: u64,
    },
    /// Anything else on the stream (an extension's notifications).
    #[non_exhaustive]
    Other {
        /// The notification method.
        method: String,
        /// Its params, as sent.
        params: Option<Value>,
    },
}

impl SubscriptionEvent {
    fn from_notification(n: JsonRpcNotification) -> Self {
        match n.method.as_str() {
            notification::TOOLS_LIST_CHANGED => Self::ToolsListChanged,
            notification::PROMPTS_LIST_CHANGED => Self::PromptsListChanged,
            notification::RESOURCES_LIST_CHANGED => Self::ResourcesListChanged,
            notification::RESOURCES_UPDATED => match n
                .params
                .as_ref()
                .and_then(|p| p.get("uri"))
                .and_then(Value::as_str)
            {
                Some(uri) => Self::ResourceUpdated {
                    uri: uri.to_owned(),
                },
                None => Self::Other {
                    method: n.method,
                    params: n.params,
                },
            },
            _ => Self::Other {
                method: n.method,
                params: n.params,
            },
        }
    }
}

/// Why a [`Subscription`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubscriptionEnd {
    /// The server closed it gracefully (its response to `subscriptions/listen`).
    Closed,
    /// The connection went away without the server closing it. The server
    /// keeps no subscription state across connections, so re-listen on a new
    /// one.
    Lost,
    /// This client cancelled it.
    Cancelled,
    /// The server cancelled it explicitly via `notifications/cancelled`.
    ServerCancelled,
}

struct Route {
    events: mpsc::Sender<JsonRpcNotification>,
    end: oneshot::Sender<SubscriptionEnd>,
    /// Notifications dropped on a full queue, reported as
    /// [`SubscriptionEvent::Lagged`].
    dropped: Arc<AtomicU64>,
}

/// The live subscriptions of one connection, by listen request id.
#[derive(Default)]
pub(crate) struct SubscriptionRoutes {
    routes: Mutex<HashMap<RequestId, Route>>,
}

/// A route registered before its listen request goes out, removed on drop.
pub(crate) struct RouteGuard {
    routes: Arc<SubscriptionRoutes>,
    id: RequestId,
    dropped: Arc<AtomicU64>,
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        self.routes.remove(&self.id);
    }
}

impl SubscriptionRoutes {
    fn remove(&self, id: &RequestId) -> Option<Route> {
        self.routes.lock().remove(id)
    }

    /// Route `id`'s notifications, before the request that opens it is sent:
    /// they may follow its acknowledgement before the caller runs again.
    pub(crate) fn register(
        self: &Arc<Self>,
        id: RequestId,
    ) -> (
        RouteGuard,
        mpsc::Receiver<JsonRpcNotification>,
        oneshot::Receiver<SubscriptionEnd>,
    ) {
        let (events, events_rx) = mpsc::channel(SUBSCRIPTION_QUEUE);
        let (end, end_rx) = oneshot::channel();
        let dropped = Arc::new(AtomicU64::new(0));
        self.routes.lock().insert(
            id.clone(),
            Route {
                events,
                end,
                dropped: Arc::clone(&dropped),
            },
        );
        (
            RouteGuard {
                routes: Arc::clone(self),
                id,
                dropped,
            },
            events_rx,
            end_rx,
        )
    }

    /// Whether `id` is a listen request of ours that is still open.
    pub(crate) fn contains(&self, id: &RequestId) -> bool {
        self.routes.lock().contains_key(id)
    }

    /// Deliver a notification that names a live subscription to its handle.
    /// The acknowledgement itself is not an event: it completes the listen
    /// request.
    pub(crate) fn deliver(&self, n: &JsonRpcNotification) {
        let Some(id) = n
            .params
            .as_ref()
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get(meta::keys::SUBSCRIPTION_ID))
            .and_then(|id| serde_json::from_value::<RequestId>(id.clone()).ok())
        else {
            return;
        };
        let routes = self.routes.lock();
        let Some(route) = routes.get(&id) else {
            return;
        };
        if n.method != notification::SUBSCRIPTIONS_ACKNOWLEDGED
            && let Err(mpsc::error::TrySendError::Full(_)) = route.events.try_send(n.clone())
        {
            // Said once per lag, and reported to the handle as `Lagged`.
            if route.dropped.fetch_add(1, Ordering::AcqRel) == 0 {
                tracing::warn!(
                    subscription = ?id,
                    "subscription is {SUBSCRIPTION_QUEUE} notifications behind; dropping"
                );
            }
        }
    }

    /// The server answered listen request `id`: its graceful close. `false` if
    /// no subscription has that id.
    pub(crate) fn close(&self, id: &RequestId) -> bool {
        match self.remove(id) {
            Some(route) => {
                let _ = route.end.send(SubscriptionEnd::Closed);
                true
            }
            None => false,
        }
    }

    /// The server explicitly cancelled listen request `id` via
    /// `notifications/cancelled`. `false` if no subscription has that id.
    pub(crate) fn cancel_from_server(&self, id: &RequestId) -> bool {
        match self.remove(id) {
            Some(route) => {
                let _ = route.end.send(SubscriptionEnd::ServerCancelled);
                true
            }
            None => false,
        }
    }

    /// The underlying stream for listen request `id` broke without a graceful
    /// server close response: mark it [`SubscriptionEnd::Lost`].
    pub(crate) fn lose(&self, id: &RequestId) -> bool {
        match self.remove(id) {
            Some(route) => {
                let _ = route.end.send(SubscriptionEnd::Lost);
                true
            }
            None => false,
        }
    }

    /// The connection is gone: every subscription on it is lost.
    pub(crate) fn lose_all(&self) {
        let routes = std::mem::take(&mut *self.routes.lock());
        for route in routes.into_values() {
            let _ = route.end.send(SubscriptionEnd::Lost);
        }
    }
}

/// A live `subscriptions/listen` subscription, from
/// [`Client::listen`](crate::Client::listen).
///
/// Read its notifications with [`next`](Self::next) (or as a
/// [`Stream`](futures::Stream)); `None` means it ended, and
/// [`end`](Self::end) says how. Dropping the handle cancels the subscription.
pub struct Subscription {
    id: RequestId,
    accepted: neutral::SubscriptionFilter,
    events: mpsc::Receiver<JsonRpcNotification>,
    end_rx: oneshot::Receiver<SubscriptionEnd>,
    ended: Option<SubscriptionEnd>,
    conn: Connection,
    _route: RouteGuard,
}

impl core::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .field("accepted", &self.accepted)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl Subscription {
    pub(crate) fn new(
        id: RequestId,
        accepted: neutral::SubscriptionFilter,
        route: (
            RouteGuard,
            mpsc::Receiver<JsonRpcNotification>,
            oneshot::Receiver<SubscriptionEnd>,
        ),
        conn: Connection,
    ) -> Self {
        let (guard, events, end_rx) = route;
        Self {
            id,
            accepted,
            events,
            end_rx,
            ended: None,
            conn,
            _route: guard,
        }
    }

    /// The subscription's id: the JSON-RPC id of its listen request, which
    /// every notification on it carries.
    #[must_use]
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// What the server agreed to send, which may be less than was asked for
    /// ("notification types the server does not support are omitted").
    #[must_use]
    pub fn accepted(&self) -> &neutral::SubscriptionFilter {
        &self.accepted
    }

    /// The next notification, or `None` once the subscription has ended.
    pub async fn next(&mut self) -> Option<SubscriptionEvent> {
        std::future::poll_fn(|cx| self.poll_event(cx)).await
    }

    /// Why the subscription ended, once [`next`](Self::next) has returned
    /// `None`; `None` while it is live.
    #[must_use]
    pub fn end(&self) -> Option<SubscriptionEnd> {
        self.ended
    }

    /// End the subscription: the server is told to stop sending.
    pub fn cancel(mut self) {
        self.cancel_on_wire();
    }

    fn cancel_on_wire(&mut self) {
        // Already over (the server closed it, or the connection went): there
        // is nothing to cancel.
        if self.ended.is_none()
            && let Ok(end) = self.end_rx.try_recv()
        {
            self.ended = Some(end);
        }
        if self.ended.is_none() {
            self.ended = Some(SubscriptionEnd::Cancelled);
            self.conn
                .cancel_on_wire(&self.id, "the client ended the subscription");
        }
    }

    fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<Option<SubscriptionEvent>> {
        if self.ended.is_some() {
            return Poll::Ready(None);
        }
        let missed = self._route.dropped.swap(0, Ordering::AcqRel);
        if missed > 0 {
            return Poll::Ready(Some(SubscriptionEvent::Lagged { missed }));
        }
        match self.events.poll_recv(cx) {
            Poll::Ready(Some(n)) => Poll::Ready(Some(SubscriptionEvent::from_notification(n))),
            Poll::Ready(None) => {
                // The route is gone, so the end was already sent (or the
                // connection dropped the sender with the route).
                self.ended = Some(self.end_rx.try_recv().unwrap_or(SubscriptionEnd::Lost));
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl futures::Stream for Subscription {
    type Item = SubscriptionEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll_event(cx)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.cancel_on_wire();
    }
}
