//! TurboMCP v4 Events extension — `io.modelcontextprotocol/events`.
//!
//! A server publishes typed event sources and delivers occurrences over
//! poll, push, or signed webhooks; a client discovers the types, subscribes,
//! and owns the resulting cursor and deduplication state. The extension is
//! defined for protocol revision `2026-07-28` and later.
//!
//! ```ignore
//! use std::sync::Arc;
//! use turbomcp_ext_events::{EventOccurrence, EventType, EventsExtension};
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
//! # Ok::<(), turbomcp_ext_events::EventsConfigError>(())
//! ```
//!
//! The extension is outside the `4.0` GA promise until its release gates
//! pass. It still implements all three delivery modes: a partial Events
//! surface must not be advertised under the official extension id.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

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
    EventHooks, EventSource, EventsConfigError, EventsExtension, EventsExtensionBuilder, HooksOnly,
    PollBatch, PollContext, SourceRequest, SubscriptionContext, WebhookConfig, WebhookRetry,
};
