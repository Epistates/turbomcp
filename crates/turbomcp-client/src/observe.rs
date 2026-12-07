//! Watching the messages a client exchanges: the seam client-side telemetry
//! (`turbomcp-telemetry`'s `ClientTelemetry`) plugs into.
//!
//! Register a [`RequestObserver`] with
//! [`ClientBuilder::with_observer`](crate::ClientBuilder::with_observer). It
//! sees every request and notification as it goes out, including the
//! handshake and retries, and the [`RequestScope`] it hands back sees how
//! each ended. It sees every request and notification the server sends too,
//! and the [`InboundScope`] it hands back for one sees how the client
//! answered it.

use serde_json::{Map, Value};
use turbomcp_core::{JsonRpcError, ProtocolVersion, RequestId};
pub use turbomcp_service::OutboundRequest;

use crate::ClientError;

/// One request or notification from the server: a sampling, elicitation or
/// roots request, a `ping`, a log message, progress, a list change.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct InboundRequest<'a> {
    /// Its JSON-RPC id, or `None` for a notification.
    pub id: Option<&'a RequestId>,
    /// The method.
    pub method: &'a str,
    /// Its params, as the server sent them (with any trace context in
    /// `_meta`).
    pub params: Option<&'a Map<String, Value>>,
    /// The revision the session settled on, once it has.
    pub protocol_version: Option<&'a ProtocolVersion>,
    /// The connection it came over, as the transport describes it.
    pub network: Option<&'a turbomcp_service::NetworkFacts>,
}

/// A client's connection, closed: its session, as far as the client is
/// concerned, is over.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ClosedSession<'a> {
    /// From connecting to closing.
    pub duration: std::time::Duration,
    /// The revision the handshake settled on, if it got that far.
    pub protocol_version: Option<&'a ProtocolVersion>,
    /// The connection, as the transport described it.
    pub network: Option<&'a turbomcp_service::NetworkFacts>,
}

/// Watches the requests and notifications a client sends and receives.
pub trait RequestObserver: Send + Sync {
    /// `request` is about to go out. The scope returned sees how it ends: a
    /// request when its response arrives, a notification once it is
    /// written to the transport.
    fn start(&self, request: &OutboundRequest<'_>) -> Box<dyn RequestScope>;

    /// `request` arrived from the server. The scope returned sees how the
    /// client answered: a request with its response, a notification once
    /// the client's handlers have had it. The default watches nothing.
    fn receive(&self, _request: &InboundRequest<'_>) -> Box<dyn InboundScope> {
        Box::new(Unobserved)
    }

    /// The client's connection closed (its last handle dropped). The default
    /// ignores it.
    fn closed(&self, _session: &ClosedSession<'_>) {}
}

/// One observed request or notification going out, from
/// [`RequestObserver::start`]. Dropped without [`finish`](Self::finish), it
/// was abandoned (its caller dropped the call or cancelled it, or the
/// connection closed before it was written).
pub trait RequestScope: Send {
    /// Entries to add to the message's `params._meta`: trace context
    /// (`traceparent`, `tracestate`, `baggage`), say. An entry the message
    /// already has is left as the caller set it.
    fn meta(&self) -> Map<String, Value> {
        Map::new()
    }

    /// The request ended with `outcome`. A notification ends with
    /// `Ok(&Value::Null)` once it is written.
    fn finish(self: Box<Self>, outcome: Result<&Value, &ClientError>);
}

/// One observed request or notification from the server, from
/// [`RequestObserver::receive`]. Dropped without [`finish`](Self::finish),
/// it was abandoned (the server cancelled it, or the connection closed).
pub trait InboundScope: Send {
    /// The span the client's handler runs in, so what the handler records
    /// nests under it. The default is no span.
    fn span(&self) -> tracing::Span {
        tracing::Span::none()
    }

    /// The client answered with `outcome`. A notification ends with
    /// `Ok(&Value::Null)` once the client's handlers have had it, or with an
    /// error if the client dropped it.
    fn finish(self: Box<Self>, outcome: Result<&Value, &JsonRpcError>);
}

/// The scope of a message nobody watches.
struct Unobserved;

impl InboundScope for Unobserved {
    fn finish(self: Box<Self>, _outcome: Result<&Value, &JsonRpcError>) {}
}
