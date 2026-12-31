//! TurboMCP v4 MCP Apps extension — `io.modelcontextprotocol/ui`.
//!
//! MCP Apps is metadata plus capability negotiation, not a server method
//! family. Servers associate tools with `ui://` HTML resources and describe
//! their sandbox requirements; hosts enforce the iframe/CSP boundary and
//! speak the `ui/*` dialect with the sandboxed app.
//!
//! ```no_run
//! # #[cfg(feature = "server")]
//! # use turbomcp_server::{IntoServerBuilder, McpServerCore};
//! # #[cfg(feature = "server")]
//! # fn install(my_server: impl McpServerCore) -> Result<(), Box<dyn std::error::Error>> {
//! use std::sync::Arc;
//! use turbomcp_ext_apps::{AppsExtension, UiResource, UiToolMeta};
//!
//! let app = UiResource::html(
//!     "ui://weather/dashboard",
//!     "Weather",
//!     "<!doctype html><html><body>Weather</body></html>",
//! )?;
//! let extension = AppsExtension::new()
//!     .with_resource(app)
//!     .with_tool_meta("weather", UiToolMeta::new("ui://weather/dashboard")?);
//! let dispatcher = my_server
//!     .into_server()
//!     .with_extension(Arc::new(extension))
//!     .build();
//! # Ok(())
//! # }
//! ```

#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod wire;

#[cfg(feature = "client")]
#[cfg_attr(docsrs, doc(cfg(feature = "client")))]
pub mod client;
#[cfg(feature = "server")]
#[cfg_attr(docsrs, doc(cfg(feature = "server")))]
pub mod server;

pub use wire::{
    EXTENSION_ID, LEGACY_RESOURCE_URI_META_KEY, MIME_TYPE, Permission, ToolVisibility, UiCsp,
    UiPermissions, UiResourceMeta, UiToolMeta,
};

#[cfg(feature = "client")]
pub use client::{
    ReadUiResourceError, UiResourceDocument, declare, read_ui_resource, resource_meta,
    resource_meta_from_contents, server_supports_apps, tool_meta,
};
#[cfg(feature = "server")]
pub use server::{AppsExtension, UiResource, UiResourceContent};

/// Why an Apps metadata value or UI resource is invalid.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AppsError {
    /// A UI resource URI must use the `ui://` scheme.
    #[error("MCP Apps resource URI must start with `ui://`, got `{0}`")]
    InvalidResourceUri(String),
    /// The only stable Apps content type is `text/html;profile=mcp-app`.
    #[error("MCP Apps resources must use `{MIME_TYPE}`, got `{0}`")]
    InvalidMimeType(String),
    /// A blob UI resource must contain valid base64.
    #[error("MCP Apps blob is not valid base64: {0}")]
    InvalidBase64(#[source] base64::DecodeError),
    /// A UI resource must carry an HTML document.
    #[error("MCP Apps HTML document must not be empty")]
    EmptyHtml,
    /// A UI resource must carry a safe, valid HTML5 document envelope.
    #[error("MCP Apps HTML document is invalid: {0}")]
    InvalidHtml(String),
    /// A CSP source expression is malformed or contains header-injection characters.
    #[error("MCP Apps CSP directive `{field}` contains invalid entry `{value}`: {reason}")]
    InvalidCsp {
        /// CSP directive field name.
        field: &'static str,
        /// Rejected entry.
        value: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// A dedicated sandbox domain is malformed or contains unsafe characters.
    #[error("MCP Apps domain `{value}` is invalid: {reason}")]
    InvalidDomain {
        /// Rejected domain value.
        value: String,
        /// Why it was rejected.
        reason: &'static str,
    },
}
