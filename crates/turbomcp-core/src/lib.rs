//! # turbomcp-core
//!
//! Foundation layer for TurboMCP v4: the cross-version-stable types every other
//! crate builds on. `no_std + alloc` (compiles on `wasm32`), with `std`-gated
//! ergonomics (awaitable cancellation, std error integration).
//!
//! ## What lives here
//!
//! - [`ProtocolVersion`] — the single version representation (wire string
//!   `"2025-11-25"` … `"2026-07-28"`).
//! - [`JsonRpcMessage`] and its envelope ([`JsonRpcRequest`],
//!   [`JsonRpcResponse`], [`JsonRpcNotification`], [`JsonRpcError`],
//!   [`RequestId`]). [`codec::decode_batch`] handles `2025-03-26` batches.
//! - [`McpError`] / [`McpResult`] — the unified error type and its JSON-RPC ↔
//!   HTTP mapping.
//! - [`Identity`] — who made the request (redaction-aware `Debug`).
//! - [`RequestContext`] — read-only request metadata + [`Extensions`] type-map.
//! - [`CancellationToken`] — always-present per-request cancellation.
//! - [`meta`] — `_meta` well-known keys and propagation policy.
//! - [`budget`] — what a peer's JSON Schema may cost before it is compiled.
//! - [`codec`] — bytes ↔ [`JsonRpcMessage`] (serde_json, or sonic-rs with
//!   `simd`), and the classification of a frame that isn't a message.
//!
//! Per-version *semantic* wire types (`CallToolRequest`, …) are codegenned into
//! `turbomcp-protocol`, not here.
#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod budget;
mod cancellation;
pub mod codec;
mod context;
pub mod envelope;
mod error;
mod icon;
mod identity;
mod jsonrpc;
pub mod meta;
mod protocol_version;
pub mod scopes;

pub use cancellation::{CancellationToken, DropGuard};
pub use context::{Extensions, Implementation, LogLevel, RequestContext, TraceContext};
pub use envelope::{ConnectionClosed, ConnectionId, McpRequest, ObservedHeaders, SessionId};
pub use error::{McpError, McpErrorKind, McpResult, codes};
pub use icon::{Icon, IconTheme};
pub use identity::{Claims, Identity, IdentityClaims};
pub use jsonrpc::{
    InvalidFrame, JsonRpcError, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, JsonRpcVersion, RequestId,
};
pub use protocol_version::ProtocolVersion;
pub use scopes::{ImpliedScopes, PrefixHierarchy, ScopeHierarchy, ScopeRules};
