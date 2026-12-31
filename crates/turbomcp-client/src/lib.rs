//! TurboMCP v4 client.
//!
//! The other half of the protocol: a [`Client`] drives an MCP server over any
//! [`Transport`], speaking version-stable
//! [`neutral`] types while handling version
//! negotiation and wire decoding internally.
//!
//! - [`Connection`] is the raw transport + request/response correlation.
//! - [`Client`] / [`ClientBuilder`] add the handshake, the negotiated
//!   [`ConnectMode`], modern `_meta` stamping, and the typed MCP API.
//! - [`connect_child`] spawns a server subprocess and connects over its stdio.
//!
//! # Revisions
//!
//! The client negotiates every published revision. It asks a server for
//! `2026-07-28` first and falls back to `initialize`, where it settles on
//! whichever of `2025-11-25`, `2025-06-18`, `2025-03-26` or `2024-11-05` the
//! server answers ([`ProtocolVersion::CLIENT_STATEFUL`]). On the two oldest
//! it declares no elicitation, refuses an `elicitation/create`, renders what
//! it sends in that revision's shapes (a `2024-11-05` server gets no audio),
//! and accepts batches on stdio and Streamable HTTP only on `2025-03-26`.
//! Each batch may contain up to [`turbomcp_core::codec::MAX_BATCH_MEMBERS`]
//! members. Invalid envelopes are handled independently after the complete
//! array passes framing checks.
//!
//! The client speaks to any [`Transport`]. The
//! Streamable HTTP one is `turbomcp-transport-http`'s `HttpClientTransport`
//! (feature `http-client`), next to the server half of the same protocol.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod cache;
mod client;
mod connection;
mod error;
mod extension;
mod handler;
mod input;
mod observe;
mod options;
#[cfg(feature = "stdio")]
mod process;
mod progress;
#[cfg(feature = "stdio")]
mod stdio;
mod subscription;
mod task;

// Standalone re-exports for types that appear in this crate's public signatures.
pub use turbomcp_core::{
    CancellationToken, Extensions, Implementation, LogLevel, ProtocolVersion, RequestId,
};
pub use turbomcp_protocol::neutral;
pub use turbomcp_service::Transport;

pub use cache::CacheConfig;
pub use client::{
    CallToolAsRequest, CallToolRequest, Client, ClientBuilder, CompleteRequest, ConnectMode,
    GetPromptRequest, ListPromptsRequest, ListResourceTemplatesRequest, ListResourcesRequest,
    ListToolsRequest, RawRequest, ReadResourceRequest,
};
pub use connection::{
    ClientTransport, Connection, DEFAULT_REQUEST_TIMEOUT, DirectRequest, DirectRequestFuture,
};
pub use error::{ClientError, ClientResult, PaginationFailure};
pub use extension::ClientExtension;
pub use handler::{
    ElicitationHandler, HandlerContext, InboundStreamOrigin, NotificationHandler, RootsHandler,
    SamplingHandler,
};
pub use observe::{
    ClosedSession, InboundRequest, InboundScope, OutboundRequest, RequestObserver, RequestScope,
};
pub use options::CallOptions;
#[cfg(feature = "stdio")]
#[cfg_attr(docsrs, doc(cfg(feature = "stdio")))]
pub use process::ServerProcess;
pub use progress::ProgressCallback;
#[cfg(feature = "stdio")]
#[cfg_attr(docsrs, doc(cfg(feature = "stdio")))]
pub use stdio::{connect_child, inherit_safe_environment};
pub use subscription::{Subscription, SubscriptionEnd, SubscriptionEvent};
pub use task::{Detached, TaskInfo, TaskPage, TaskStatus, ToolTask};

/// Re-exported so implementers of [`ElicitationHandler`] can write
/// `#[async_trait]` without taking a direct dependency on the crate.
pub use async_trait::async_trait;
