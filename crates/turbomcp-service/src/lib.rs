//! # turbomcp-service
//!
//! The service layer: the `tower`-shaped protocol seam, the transport trait,
//! and the shared RPC middleware that sits between them.
//!
//! - [`McpService`] — the protocol seam. Every server, every middleware layer,
//!   reduces to `tower::Service<McpRequest, Response = Option<JsonRpcMessage>,
//!   Error = ProtocolError>`. Notifications produce `None`. An [`McpRequest`]
//!   is the message plus the typed facts its transport attached (connection,
//!   session, identity, and the [`Peer`] that reaches the client).
//! - [`Peer`] — where server-initiated messages to one connection go.
//! - [`Transport`] — a bidirectional `JsonRpcMessage` channel (stdio, HTTP, WS).
//! - [`ServerHandle`] / [`Serve`] — a server as its transports see it, and a
//!   transport that can run one: the one serving path every transport shares.
//! - [`ProtocolError`] — the service/transport boundary error. User errors
//!   render through `McpError::to_jsonrpc_error`.
//! - [`TracingLayer`] — the first shared RPC middleware.
//! - [`io`] — newline-delimited JSON-RPC over any byte stream
//!   ([`LineTransport`](io::LineTransport)), specialized to stdin/stdout by
//!   [`stdio`](io::stdio).
//!
//! User errors (`McpError`) are *not* `ProtocolError`s: they become JSON-RPC
//! error responses inside the `Ok` arm. `ProtocolError` is for parse failures,
//! version mismatches, and dead transports.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod admission;
mod auth;
mod budget;
mod error;
mod host;
#[cfg(feature = "stdio")]
#[cfg_attr(docsrs, doc(cfg(feature = "stdio")))]
pub mod io;
mod mcp_headers;
pub mod memory;
mod middleware;
mod network;
mod observe;
mod panic;
mod peer;
mod ratelimit;
mod serve;
mod session;
mod session_observer;
mod target;
mod transport;

pub use auth::{
    AuthDecision, AuthFuture, HttpAuthenticator, ScopeChallenge, SubjectToken, bearer_of,
};
pub use budget::{BudgetExceeded, BudgetKey, BudgetSlot, KeyedBudget};
pub use error::ProtocolError;
pub use host::{Pipe, Serve, ServerHandle};
pub use middleware::{
    BoxError, MapBoxError, MapBoxErrorLayer, Timeout, TimeoutLayer, Tracing, TracingLayer,
};
pub use network::NetworkFacts;
pub use observe::{OutboundRequest, PeerObserver, PeerScope};
pub use peer::{Delivery, Peer, PeerClosed, Reserved, Unsent};
#[cfg(feature = "governor")]
#[cfg_attr(docsrs, doc(cfg(feature = "governor")))]
pub use ratelimit::GovernorRateLimiter;
pub use ratelimit::{AsyncRateLimiter, RateKey, RateLimitFuture, RateLimiter};
pub use serve::{ServeConfig, serve, serve_with};
pub use session::{SessionAdmitFuture, SessionTerminator, SessionView, TerminateFuture};
pub use session_observer::{EndedSession, SessionEndReason, SessionObserver, StartedSession};
pub use transport::{
    HttpFailure, ParamHeaders, RelatedRequest, Transport, TransportCapabilities, TransportFailure,
    WireVersion,
};

pub use turbomcp_core::CancellationToken;

/// Service Provider Interface (SPI) for custom transports, extensions, and
/// telemetry layers.
///
/// Built-in transports (`turbomcp-transport-http`, `LineTransport`) and
/// middleware build on these primitives; third-party transports can use the
/// exact same admission, panic-containment, stream-registry, and mirrored-header
/// helpers.
pub mod spi {
    pub use crate::admission::{Admission, AdmissionSlot, ReleaseOnDrop};
    pub use crate::budget::{BudgetExceeded, BudgetKey, BudgetSlot, KeyedBudget};
    pub use crate::host::close_then_shut_down;
    /// `Mcp-Param-*` / `x-mcp-header` mirror encoding and validation (SEP-2243).
    pub mod mcp_headers {
        pub use crate::mcp_headers::*;
    }
    pub use crate::network::client_key;
    pub use crate::observe::merge_meta;
    pub use crate::panic::{
        call_catching_panics, catch_handler_panic, catch_panic, ready_catching_panics,
    };
    pub use crate::peer::{SessionStreams, StreamGuard};
    pub use crate::serve::ReplyQueued;
    pub use crate::session_observer::ConnectionFailed;
    pub use crate::target::TargetFound;
}

use turbomcp_core::JsonRpcMessage;
pub use turbomcp_core::McpRequest;

/// The protocol seam, as a marker trait over the canonical `tower::Service`
/// shape. Blanket-implemented: anything with the right `Service` signature *is*
/// an `McpService`, so users never implement this directly.
pub trait McpService:
    tower::Service<McpRequest, Response = Option<JsonRpcMessage>, Error = ProtocolError>
    + Send
    + 'static
{
}

impl<T> McpService for T where
    T: tower::Service<McpRequest, Response = Option<JsonRpcMessage>, Error = ProtocolError>
        + Send
        + 'static
{
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Poll};
    use tower::{Service, ServiceExt};
    use turbomcp_core::{JsonRpcRequest, JsonRpcResponse};

    /// A trivial echo service: replies to requests, drops notifications.
    #[derive(Clone)]
    struct Echo;

    impl Service<McpRequest> for Echo {
        type Response = Option<JsonRpcMessage>;
        type Error = ProtocolError;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: McpRequest) -> Self::Future {
            let req = req.message;
            let reply = match req {
                JsonRpcMessage::Request(r) => Some(
                    JsonRpcResponse::success(r.id, serde_json::json!({"echo": r.method})).into(),
                ),
                _ => None,
            };
            std::future::ready(Ok(reply))
        }
    }

    fn assert_mcp_service<S: McpService>(_: &S) {}

    #[tokio::test]
    async fn blanket_impl_and_tracing_layer_compose() {
        use tower::Layer;
        let svc = TracingLayer.layer(Echo);
        assert_mcp_service(&svc);

        let mut svc = svc;
        let req: JsonRpcMessage = JsonRpcRequest::new(7, "tools/list", None).into();
        let resp = svc.ready().await.unwrap().call(req.into()).await.unwrap();
        match resp {
            Some(JsonRpcMessage::Response(r)) => {
                assert_eq!(r.result.unwrap()["echo"], "tools/list");
            }
            other => panic!("expected response, got {other:?}"),
        }
    }

    #[test]
    fn protocol_error_codes() {
        assert_eq!(
            ProtocolError::Parse("x".into()).jsonrpc_code(),
            turbomcp_core::codes::PARSE_ERROR
        );
        assert_eq!(
            ProtocolError::UnknownSession("x".into()).jsonrpc_code(),
            turbomcp_core::codes::NO_ACTIVE_SESSION
        );
    }
}
