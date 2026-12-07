//! Watching the requests and notifications one side of a connection sends:
//! the seam telemetry plugs into. A client's observer is
//! `turbomcp_client::RequestObserver`; a server's is [`PeerObserver`], which
//! watches what goes to the client through a [`Peer`](crate::Peer).

use serde_json::{Map, Value};
use turbomcp_core::{ProtocolVersion, RequestId};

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
