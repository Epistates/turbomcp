//! Wire types for `io.modelcontextprotocol/events`.
//!
//! These mirror the extension's `2026-07-28` schema. Every result this
//! extension defines is a standard `Result` carrying
//! `resultType: "complete"`; cursors are opaque to clients.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use turbomcp_core::JsonRpcError;

/// The extension identifier.
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/events";

/// `events/list`.
pub const EVENTS_LIST: &str = "events/list";
/// `events/poll`.
pub const EVENTS_POLL: &str = "events/poll";
/// `events/stream`.
pub const EVENTS_STREAM: &str = "events/stream";
/// `events/subscribe`.
pub const EVENTS_SUBSCRIBE: &str = "events/subscribe";
/// `events/unsubscribe`.
pub const EVENTS_UNSUBSCRIBE: &str = "events/unsubscribe";

/// `notifications/events/list_changed`.
pub const NOTIFICATIONS_EVENTS_LIST_CHANGED: &str = "notifications/events/list_changed";
/// `notifications/events/active`.
pub const NOTIFICATIONS_EVENTS_ACTIVE: &str = "notifications/events/active";
/// `notifications/events/event`.
pub const NOTIFICATIONS_EVENTS_EVENT: &str = "notifications/events/event";
/// `notifications/events/error`.
pub const NOTIFICATIONS_EVENTS_ERROR: &str = "notifications/events/error";
/// `notifications/events/heartbeat`.
pub const NOTIFICATIONS_EVENTS_HEARTBEAT: &str = "notifications/events/heartbeat";
/// `notifications/events/terminated`.
pub const NOTIFICATIONS_EVENTS_TERMINATED: &str = "notifications/events/terminated";

/// The result-type discriminator every Events result carries.
pub const RESULT_TYPE_COMPLETE: &str = "complete";

/// A delivery mechanism an event type can offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryMode {
    /// Request/response `events/poll`.
    Poll,
    /// Long-lived `events/stream`.
    Push,
    /// Server-to-server `events/subscribe` callback delivery.
    Webhook,
}

impl DeliveryMode {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Push => "push",
            Self::Webhook => "webhook",
        }
    }
}

/// One entry in `events/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventType {
    /// Stable event type name.
    pub name: String,
    /// Human-readable display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What causes an occurrence of this event.
    pub description: String,
    /// Delivery modes this event type supports (any non-empty subset).
    pub delivery: Vec<DeliveryMode>,
    /// JSON Schema for subscription arguments.
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    /// JSON Schema for `EventOccurrence.data`.
    #[serde(rename = "payloadSchema")]
    pub payload_schema: Value,
    /// Protocol/extension metadata.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

impl EventType {
    /// Describe an event type. Delivery modes default to all three; narrow
    /// them with [`delivery`](Self::delivery) or let the extension infer them
    /// from its configured sources.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        payload_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            title: None,
            description: description.into(),
            delivery: vec![
                DeliveryMode::Poll,
                DeliveryMode::Push,
                DeliveryMode::Webhook,
            ],
            input_schema,
            payload_schema,
            meta: None,
        }
    }

    /// Set the human-readable title.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Replace the advertised delivery modes.
    #[must_use]
    pub fn with_delivery(mut self, modes: impl IntoIterator<Item = DeliveryMode>) -> Self {
        self.delivery = modes.into_iter().collect();
        self
    }

    /// Attach protocol metadata.
    #[must_use]
    pub fn with_meta(mut self, meta: Map<String, Value>) -> Self {
        self.meta = Some(meta);
        self
    }

    /// Whether this descriptor offers `mode`.
    #[must_use]
    pub fn supports(&self, mode: DeliveryMode) -> bool {
        self.delivery.contains(&mode)
    }
}

/// `events/list` params.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ListEventsParams {
    /// Opaque pagination cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// `events/list` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ListEventsResult {
    /// Always `complete`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// One page of event types.
    pub events: Vec<EventType>,
    /// Present when another page is available.
    #[serde(
        rename = "nextCursor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_cursor: Option<String>,
}

/// Subscription arguments, kept as a JSON object.
pub type Arguments = Map<String, Value>;

/// `events/poll` params.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PollParams {
    /// Event type name.
    pub name: String,
    /// Subscription arguments.
    #[serde(default)]
    pub arguments: Arguments,
    /// Resume position; `null`/absent starts from now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Replay floor relative to now.
    #[serde(rename = "maxAgeMs", default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    /// Maximum events in this response.
    #[serde(rename = "maxEvents", default, skip_serializing_if = "Option::is_none")]
    pub max_events: Option<std::num::NonZeroUsize>,
}

/// One event occurrence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventOccurrence {
    /// Stable upstream event id, for client-side deduplication.
    #[serde(rename = "eventId")]
    pub event_id: String,
    /// Event type name.
    pub name: String,
    /// RFC 3339 timestamp.
    pub timestamp: String,
    /// Payload conforming to the event type's `payloadSchema`.
    pub data: Value,
    /// Subscription position after this event (push/webhook only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Protocol/extension metadata.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

impl EventOccurrence {
    /// An occurrence stamped with the current time.
    #[must_use]
    pub fn now(name: impl Into<String>, data: Value) -> Self {
        let now = time::OffsetDateTime::now_utc();
        let timestamp = now
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned());
        Self {
            event_id: String::new(),
            name: name.into(),
            timestamp,
            data,
            cursor: None,
            meta: None,
        }
    }

    /// Set the stable upstream id.
    #[must_use]
    pub fn with_event_id(mut self, event_id: impl Into<String>) -> Self {
        self.event_id = event_id.into();
        self
    }

    /// Set an explicit RFC 3339 occurrence time.
    #[must_use]
    pub fn with_timestamp(mut self, timestamp: impl Into<String>) -> Self {
        self.timestamp = timestamp.into();
        self
    }

    /// Set the subscription cursor attached to this occurrence.
    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<String>) -> Self {
        self.cursor = cursor;
        self
    }
}

/// `events/poll` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PollResult {
    /// Always `complete`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// Events after the supplied cursor.
    pub events: Vec<EventOccurrence>,
    /// Position to persist and pass on the next poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Events were skipped.
    pub truncated: bool,
    /// More events are available immediately.
    #[serde(rename = "hasMore")]
    pub has_more: bool,
    /// Recommended delay before the next poll.
    #[serde(rename = "nextPollMs")]
    pub next_poll_ms: u64,
}

/// `events/stream` params.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct StreamParams {
    /// Event type name.
    pub name: String,
    /// Subscription arguments.
    #[serde(default)]
    pub arguments: Arguments,
    /// Resume position; `null`/absent starts from now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Replay floor relative to now.
    #[serde(rename = "maxAgeMs", default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    /// Suggested heartbeat interval.
    #[serde(
        rename = "heartbeatMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub heartbeat_ms: Option<u64>,
}

/// `notifications/events/active` params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveParams {
    /// Current subscription position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// The server started after the supplied cursor.
    pub truncated: bool,
    /// Granted heartbeat interval.
    #[serde(rename = "heartbeatMs")]
    pub heartbeat_ms: u64,
    /// Correlation metadata.
    #[serde(rename = "_meta")]
    pub meta: Map<String, Value>,
}

/// `notifications/events/heartbeat` params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatParams {
    /// Current subscription position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Correlation metadata.
    #[serde(rename = "_meta")]
    pub meta: Map<String, Value>,
}

/// `notifications/events/error` and `terminated` params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamErrorParams {
    /// The error.
    pub error: JsonRpcError,
    /// Correlation metadata.
    #[serde(rename = "_meta")]
    pub meta: Map<String, Value>,
}

/// The final result of an `events/stream` request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamEventsResult {
    /// Always `complete`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// Correlation metadata.
    #[serde(rename = "_meta")]
    pub meta: Map<String, Value>,
}

/// Webhook callback coordinates and signing secret.
#[derive(Clone, Deserialize, Serialize)]
pub struct WebhookDelivery {
    /// Always `webhook`.
    pub mode: String,
    /// HTTPS callback URL.
    pub url: String,
    /// Standard Webhooks secret (`whsec_` + base64 of 24–64 bytes).
    pub secret: String,
}

impl core::fmt::Debug for WebhookDelivery {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebhookDelivery")
            .field("mode", &self.mode)
            .field("url", &self.url)
            .field("secret", &"[redacted]")
            .finish()
    }
}

/// `events/subscribe` params.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubscribeParams {
    /// Event type name.
    pub name: String,
    /// Subscription arguments.
    #[serde(default)]
    pub arguments: Arguments,
    /// Webhook delivery target.
    pub delivery: WebhookDelivery,
    /// Resume position; `null`/absent starts from now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Replay floor relative to now.
    #[serde(rename = "maxAgeMs", default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
    /// Suggested TTL. Omitted uses the server default; `null` requests no
    /// expiry.
    #[serde(
        rename = "ttlMs",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_nullable"
    )]
    pub ttl_ms: Option<Option<u64>>,
}

fn deserialize_optional_nullable<'de, D>(deserializer: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<u64>::deserialize(deserializer)?))
}

/// Delivery health reported on a webhook refresh.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryStatus {
    /// Whether the server is currently delivering.
    pub active: bool,
    /// Last successful delivery time (RFC 3339).
    #[serde(
        rename = "lastDeliveryAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_delivery_at: Option<String>,
    /// Fixed failure category; never raw endpoint detail.
    #[serde(rename = "lastError", default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// The server is delaying, not failing, deliveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throttled: Option<bool>,
    /// How long the throttle is expected to last.
    #[serde(
        rename = "retryAfterMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub retry_after_ms: Option<u64>,
    /// When the current failure streak began (RFC 3339).
    #[serde(
        rename = "failedSince",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub failed_since: Option<String>,
}

/// `events/subscribe` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubscribeResult {
    /// Always `complete`.
    #[serde(rename = "resultType")]
    pub result_type: String,
    /// Deterministic routing handle for this subscription key.
    pub id: String,
    /// Expiry after which the subscription lapses, or `null` for no expiry.
    #[serde(rename = "refreshBefore")]
    pub refresh_before: Option<String>,
    /// Safe-to-persist delivery watermark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Delivery began after the supplied cursor.
    pub truncated: bool,
    /// Present when refreshing an existing subscription.
    #[serde(
        rename = "deliveryStatus",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub delivery_status: Option<DeliveryStatus>,
}

/// `events/unsubscribe` params.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UnsubscribeParams {
    /// Event type name.
    pub name: String,
    /// Subscription arguments.
    #[serde(default)]
    pub arguments: Arguments,
    /// Callback URL; the secret is neither needed nor accepted.
    pub delivery: UnsubscribeDelivery,
}

/// The callback half of an unsubscribe key.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UnsubscribeDelivery {
    /// Callback URL.
    pub url: String,
}

/// An empty result (`events/unsubscribe`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmptyResult {
    /// Always `complete`.
    #[serde(rename = "resultType")]
    pub result_type: String,
}

impl EmptyResult {
    /// A complete empty result.
    #[must_use]
    pub fn complete() -> Self {
        Self {
            result_type: RESULT_TYPE_COMPLETE.to_owned(),
        }
    }
}

/// A non-event webhook body. A body without a top-level `type` is an
/// [`EventOccurrence`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ControlEnvelope {
    /// The receiver must echo `challenge` in its `2xx` body.
    Verification {
        /// Single-use nonce.
        challenge: String,
    },
    /// The client's cursor fell behind; persist the fresh one.
    Gap {
        /// Fresh safe-to-persist cursor.
        cursor: String,
    },
    /// The subscription ended.
    Terminated {
        /// Why it ended.
        error: JsonRpcError,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn occurrence_omits_absent_cursor_and_meta() {
        let value = serde_json::to_value(EventOccurrence {
            event_id: "evt_1".into(),
            name: "x".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            data: json!({}),
            cursor: None,
            meta: None,
        })
        .unwrap();
        assert_eq!(value.get("cursor"), None);
        assert_eq!(value.get("_meta"), None);
    }

    #[test]
    fn control_envelopes_use_the_type_discriminator() {
        let verification = ControlEnvelope::Verification {
            challenge: "n".into(),
        };
        assert_eq!(
            serde_json::to_value(verification).unwrap(),
            json!({"type": "verification", "challenge": "n"})
        );
        let gap: ControlEnvelope =
            serde_json::from_value(json!({"type": "gap", "cursor": "c"})).unwrap();
        assert_eq!(gap, ControlEnvelope::Gap { cursor: "c".into() });
    }

    #[test]
    fn ttl_distinguishes_omitted_null_and_value() {
        let omitted: SubscribeParams = serde_json::from_value(json!({
            "name": "x",
            "delivery": {"mode": "webhook", "url": "https://e.example", "secret": "s"}
        }))
        .unwrap();
        assert_eq!(omitted.ttl_ms, None);

        let null: SubscribeParams = serde_json::from_value(json!({
            "name": "x",
            "delivery": {"mode": "webhook", "url": "https://e.example", "secret": "s"},
            "ttlMs": null
        }))
        .unwrap();
        assert_eq!(null.ttl_ms, Some(None));

        let finite: SubscribeParams = serde_json::from_value(json!({
            "name": "x",
            "delivery": {"mode": "webhook", "url": "https://e.example", "secret": "s"},
            "ttlMs": 1000
        }))
        .unwrap();
        assert_eq!(finite.ttl_ms, Some(Some(1000)));
    }
}

#[test]
fn poll_limit_is_positive_when_present() {
    let params = |n| {
        serde_json::from_value::<PollParams>(serde_json::json!({"name":"deploys","maxEvents":n}))
    };
    assert!(params(0).is_err());
    assert_eq!(params(1).unwrap().max_events.unwrap().get(), 1);
}
