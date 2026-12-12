//! Watching the requests and notifications one side of a connection sends:
//! the seam telemetry plugs into. A client's observer is
//! `turbomcp_client::RequestObserver`; a server's is [`PeerObserver`], which
//! watches what goes to the client through a [`Peer`](crate::Peer).

use std::sync::Arc;

use serde_json::{Map, Value};
use turbomcp_core::{McpError, ProtocolVersion, RequestId};

use crate::NetworkFacts;

/// One request or notification on its way out. JSON-RPC defines a
/// notification as a request without an id.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct OutboundRequest<'a> {
    /// The JSON-RPC id it goes out under, or `None` for a notification.
    pub id: Option<&'a RequestId>,
    /// The method.
    pub method: &'a str,
    /// Its params, as the sender built them.
    pub params: Option<&'a Map<String, Value>>,
    /// The revision it goes out under, when the sender knows it.
    pub protocol_version: Option<&'a ProtocolVersion>,
    /// The connection it rides, as the transport describes it.
    pub network: Option<&'a NetworkFacts>,
}

impl<'a> OutboundRequest<'a> {
    /// A request (with its `id`) or a notification (without one) for
    /// `method`, with `params`.
    #[must_use]
    pub fn new(
        id: Option<&'a RequestId>,
        method: &'a str,
        params: Option<&'a Map<String, Value>>,
    ) -> Self {
        Self {
            id,
            method,
            params,
            protocol_version: None,
            network: None,
        }
    }

    /// The revision it goes out under.
    #[must_use]
    pub fn with_protocol_version(mut self, version: Option<&'a ProtocolVersion>) -> Self {
        self.protocol_version = version;
        self
    }

    /// The connection it rides.
    #[must_use]
    pub fn with_network(mut self, network: Option<&'a NetworkFacts>) -> Self {
        self.network = network;
        self
    }
}

/// Watches the requests and notifications a server sends its client
/// through a [`Peer`](crate::Peer): sampling, elicitation and roots requests,
/// log messages, progress, list changes. The server's counterpart of the
/// client's `RequestObserver`; a peer reports to it once
/// [`Peer::observed_by`](crate::Peer::observed_by) attaches it.
pub trait PeerObserver: Send + Sync {
    /// `request` is about to go out. The scope returned sees how it ends: a
    /// request when the client's answer arrives, a notification once it is
    /// queued on the connection.
    fn start(&self, request: &OutboundRequest<'_>) -> Box<dyn PeerScope>;
}

/// One observed request or notification a server sends, from
/// [`PeerObserver::start`]. Dropped without [`finish`](Self::finish), it was
/// abandoned (the handler waiting on it was cancelled).
pub trait PeerScope: Send {
    /// Entries to add to the message's `params._meta`: trace context, say.
    /// An entry the message already has is left as the server set it.
    fn meta(&self) -> Map<String, Value> {
        Map::new()
    }

    /// It ended with `outcome`: the client's result, or why there is none
    /// (the client's own error is an [`McpErrorKind::Rpc`](turbomcp_core::McpErrorKind::Rpc) with its code). A
    /// notification ends with `Ok(&Value::Null)` once it is queued.
    fn finish(self: Box<Self>, outcome: Result<&Value, &McpError>);
}

/// The observers a [`Peer`](crate::Peer) reports to, and what they are told
/// about the connection.
#[derive(Clone)]
pub(crate) struct Watch {
    observers: Vec<Arc<dyn PeerObserver>>,
    network: Option<NetworkFacts>,
    version: Option<ProtocolVersion>,
}

impl core::fmt::Debug for Watch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Watch")
            .field("observers", &self.observers.len())
            .finish_non_exhaustive()
    }
}

impl Watch {
    /// `watch` with `observer` added; the first observer's facts stay.
    pub(crate) fn adding(
        watch: Option<&Arc<Self>>,
        observer: Arc<dyn PeerObserver>,
        network: Option<NetworkFacts>,
        version: Option<ProtocolVersion>,
    ) -> Arc<Self> {
        let mut watch = watch.map_or_else(
            || Self {
                observers: Vec::new(),
                network,
                version,
            },
            |w| Self::clone(w),
        );
        watch.observers.push(observer);
        Arc::new(watch)
    }

    /// Start every observer on a request (with its `id`) or notification for
    /// `method`, merging their `_meta` entries into `params`.
    pub(crate) fn start(
        &self,
        id: Option<&RequestId>,
        method: &str,
        params: &mut Option<Value>,
    ) -> Box<dyn PeerScope> {
        let scopes: Vec<Box<dyn PeerScope>> = self
            .observers
            .iter()
            .map(|observer| {
                observer.start(
                    &OutboundRequest::new(id, method, params.as_ref().and_then(Value::as_object))
                        .with_protocol_version(self.version.as_ref())
                        .with_network(self.network.as_ref()),
                )
            })
            .collect();
        for scope in &scopes {
            merge_meta(params, scope.meta());
        }
        Box::new(Scopes(scopes))
    }
}

/// Every observer's scope for one message.
struct Scopes(Vec<Box<dyn PeerScope>>);

impl PeerScope for Scopes {
    fn finish(self: Box<Self>, outcome: Result<&Value, &McpError>) {
        for scope in self.0 {
            scope.finish(outcome);
        }
    }
}

/// Merge `extra` into `params._meta`, creating either as needed and keeping
/// whatever the sender already set. Params that aren't an object are left
/// alone.
pub fn merge_meta(params: &mut Option<Value>, extra: Map<String, Value>) {
    if extra.is_empty() {
        return;
    }
    let params = params.get_or_insert_with(|| Value::Object(Map::new()));
    let Some(params) = params.as_object_mut() else {
        return;
    };
    let Some(meta) = params
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        return;
    };
    for (key, value) in extra {
        meta.entry(key).or_insert(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merged_meta_keeps_what_the_caller_set() {
        let mut params = Some(json!({ "name": "t", "_meta": { "traceparent": "mine" } }));
        let mut extra = Map::new();
        extra.insert("traceparent".into(), json!("observer"));
        extra.insert("baggage".into(), json!("k=v"));
        merge_meta(&mut params, extra);
        let meta = &params.unwrap()["_meta"];
        assert_eq!(meta["traceparent"], "mine");
        assert_eq!(meta["baggage"], "k=v");

        let mut none = None;
        let mut extra = Map::new();
        extra.insert("traceparent".into(), json!("t"));
        merge_meta(&mut none, extra);
        assert_eq!(none.unwrap()["_meta"]["traceparent"], "t");
    }
}
