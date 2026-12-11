//! The extension's named JSON-RPC errors.
//!
//! The five `-32023..-32027` codes are general-purpose allocations, not
//! Events-private numbers. Construct them here so every call site carries the
//! typed `data` discriminator the specification defines.

use serde_json::{Value, json};
use turbomcp_core::{McpError, codes};

/// `NotFound` (`-32023`).
#[must_use]
pub fn not_found(kind: &str, message: impl Into<String>) -> McpError {
    McpError::rpc(codes::NOT_FOUND, message).with_data(json!({ "kind": kind }))
}

/// `Forbidden` (`-32024`).
#[must_use]
pub fn forbidden(message: impl Into<String>) -> McpError {
    McpError::rpc(codes::FORBIDDEN, message)
}

/// `ResourceExhausted` (`-32025`).
#[must_use]
pub fn resource_exhausted(limit: &str, max: Option<usize>) -> McpError {
    let mut data = json!({ "limit": limit });
    if let Some(max) = max {
        data["max"] = json!(max);
    }
    McpError::rpc(codes::RESOURCE_EXHAUSTED, "ResourceExhausted").with_data(data)
}

/// `Unsupported` (`-32026`) for a delivery mode.
#[must_use]
pub fn unsupported_delivery(mode: &str) -> McpError {
    McpError::rpc(codes::UNSUPPORTED, "Unsupported")
        .with_data(json!({ "feature": "deliveryMode", "value": mode }))
}

/// `Unsupported` (`-32026`) for a changed schema.
#[must_use]
pub fn schema_changed(feature: &str) -> McpError {
    McpError::rpc(codes::UNSUPPORTED, "Unsupported")
        .with_data(json!({ "feature": feature, "reason": "schema_changed" }))
}

/// `CallbackEndpointError` (`-32027`).
#[must_use]
pub fn callback_endpoint(reason: &str) -> McpError {
    McpError::rpc(codes::CALLBACK_ENDPOINT_ERROR, "CallbackEndpointError")
        .with_data(json!({ "reason": reason }))
}

/// Extract a nested `error` object from an `McpError` for a control envelope.
#[must_use]
pub fn wire_error(error: &McpError) -> turbomcp_core::JsonRpcError {
    error.to_jsonrpc_error(&turbomcp_core::ProtocolVersion::V2026_07_28)
}

/// The fixed delivery-failure categories `lastError` and
/// `CallbackEndpointError.data.reason` may carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryFailure {
    /// TCP connection refused.
    ConnectionRefused,
    /// Request timed out.
    Timeout,
    /// TLS handshake/certificate failure.
    Tls,
    /// Endpoint answered `4xx`.
    Http4xx,
    /// Endpoint answered `5xx`.
    Http5xx,
    /// Verification challenge was not echoed correctly.
    ChallengeFailed,
}

impl DeliveryFailure {
    /// The wire category string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionRefused => "connection_refused",
            Self::Timeout => "timeout",
            Self::Tls => "tls_error",
            Self::Http4xx => "http_4xx",
            Self::Http5xx => "http_5xx",
            Self::ChallengeFailed => "challenge_failed",
        }
    }
}

/// Build the `data` object for a delivery-failure category.
#[must_use]
pub fn failure_data(reason: DeliveryFailure) -> Value {
    json!({ "reason": reason.as_str() })
}
