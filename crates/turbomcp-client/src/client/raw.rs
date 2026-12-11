//! A raw request with explicit transport and timeout control.

use std::time::Duration;

use serde_json::{Map, Value};
use turbomcp_core::{Extensions, RequestId};

use crate::connection::Wait;
use crate::{Client, ClientResult};

/// An untyped JSON-RPC request started by [`Client::raw_request`].
///
/// The request id is minted when the builder is created, so the caller can
/// register routes for server messages that may arrive before the response.
/// The negotiated protocol envelope is stamped when the request is sent.
#[must_use = "raw requests do nothing until sent"]
pub struct RawRequest {
    client: Client,
    id: RequestId,
    method: String,
    params: Map<String, Value>,
    facts: Extensions,
    wait: Wait,
}

impl RawRequest {
    pub(super) fn new(client: Client, method: String, params: Map<String, Value>) -> Self {
        let id = client.connection().mint_id();
        Self {
            client,
            id,
            method,
            params,
            facts: Extensions::new(),
            wait: Wait::default(),
        }
    }

    /// The id this request will carry.
    #[must_use]
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// Attach transport facts, such as `ParamHeaders` for `x-mcp-header`.
    pub fn with_facts(mut self, facts: Extensions) -> Self {
        self.facts = facts;
        self
    }

    /// Replace the connection's default request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.wait.timeout = Some(timeout);
        self.wait.no_timeout = false;
        self
    }

    /// Disable the request timeout entirely.
    ///
    /// Use this for a request whose lifetime is the protocol's business, not
    /// the default RPC deadline — `events/stream` is liveness-checked by its
    /// heartbeat instead. Dropping the returned future still cancels it.
    pub fn without_timeout(mut self) -> Self {
        self.wait.no_timeout = true;
        self
    }

    /// Send the request and await its JSON-RPC result.
    ///
    /// # Errors
    /// Propagates RPC, transport, and timeout failures.
    pub async fn send(mut self) -> ClientResult<Value> {
        self.client.stamp_version(&mut self.params, &mut self.facts);
        self.client
            .connection()
            .request_as(
                self.id,
                self.method,
                Some(Value::Object(self.params)),
                self.facts,
                self.wait,
            )
            .await
    }
}
