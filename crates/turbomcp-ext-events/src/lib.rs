//! TurboMCP v4 Events extension — `io.modelcontextprotocol/events`.
//!
//! A server publishes typed event sources and delivers occurrences over
//! poll, push, or signed webhooks; a client discovers the types, subscribes,
//! and owns the resulting cursor and deduplication state. The extension is
//! defined for protocol revision `2026-07-28` and later.
//!
//! Server push streams buffer at most 128 live items and 4 MiB of compact
//! JSON by default. Configure `EventsExtensionBuilder::with_push_buffer`
//! to tune the limits. A slow reader receives `ResourceExhausted` and can
//! reconnect with its last processed cursor. Inspect `truncated` on the
//! next active notification to detect lost history.
//!
//! ```no_run
//! # #[cfg(feature = "server")]
//! # use turbomcp_server::{IntoServerBuilder, McpServerCore};
//! # #[cfg(feature = "server")]
//! # fn install(my_server: impl McpServerCore) -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use turbomcp_ext_events::{EventType, EventsExtension};
//!
//! let events = EventsExtension::builder()
//!     .event(EventType::new(
//!         "deploy.finished",
//!         "A deployment finished",
//!         serde_json::json!({"type": "object"}),
//!         serde_json::json!({"type": "object"}),
//!     ))
//!     .build()?;
//! let dispatcher = my_server
//!     .into_server()
//!     .with_extension(Arc::new(events))
//!     .build();
//! # Ok(())
//! # }
//! ```
//!
//! The extension is outside the `4.0` GA promise until its release gates
//! pass. It still implements all three delivery modes: a partial Events
//! surface must not be advertised under the official extension id.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

#[cfg(feature = "schema-validation")]
mod schema;
#[cfg(feature = "schema-validation")]
pub use schema::EventSchemas;

pub mod errors;
pub mod signature;
pub mod wire;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client;
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub mod server;

pub use signature::{
    SUBSCRIPTION_ID, WEBHOOK_ID, WEBHOOK_SIGNATURE, WEBHOOK_TIMESTAMP, decode_secret,
    generate_secret, sign, verify, verify_any,
};
pub use wire::{
    ActiveParams, Arguments, ControlEnvelope, DeliveryMode, DeliveryStatus, EVENTS_LIST,
    EVENTS_POLL, EVENTS_STREAM, EVENTS_SUBSCRIBE, EVENTS_UNSUBSCRIBE, EXTENSION_ID, EmptyResult,
    EventOccurrence, EventType, HeartbeatParams, ListEventsParams, ListEventsResult,
    NOTIFICATIONS_EVENTS_ACTIVE, NOTIFICATIONS_EVENTS_ERROR, NOTIFICATIONS_EVENTS_EVENT,
    NOTIFICATIONS_EVENTS_HEARTBEAT, NOTIFICATIONS_EVENTS_LIST_CHANGED,
    NOTIFICATIONS_EVENTS_TERMINATED, PollParams, PollResult, RESULT_TYPE_COMPLETE,
    StreamErrorParams, StreamEventsResult, StreamParams, SubscribeParams, SubscribeResult,
    UnsubscribeDelivery, UnsubscribeParams, WebhookDelivery,
};

#[cfg(feature = "client")]
pub use client::{
    Deduplicator, EventStream, EventStreamItem, EventsClient, WebhookReceiver, WebhookRequest,
    WebhookResponse,
};
#[cfg(feature = "server")]
pub use server::{
    EventHooks, EventSource, EventsExtension, EventsExtensionBuilder, HooksOnly, PollBatch,
    PollContext, SourceRequest, SubscriptionContext, WebhookConfig, WebhookLimits, WebhookRetry,
};

#[cfg(any(feature = "server", feature = "schema-validation"))]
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
        min: std::time::Duration,
        /// Requested maximum.
        max: std::time::Duration,
    },
}
