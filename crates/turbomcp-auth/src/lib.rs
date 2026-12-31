//! TurboMCP v4 OAuth 2.1 resource server and client.
//!
//! An MCP HTTP server is an OAuth 2.1 resource server: it validates the bearer
//! tokens clients present and tells clients where to get them. This crate
//! provides that validation (JWTs with `JwtValidator`, feature `jwt`; opaque tokens by
//! RFC 7662 introspection with `IntrospectionValidator`, feature
//! `introspection`), plus the RFC 9728 metadata document and the
//! `WWW-Authenticate` challenges. The **client half** — discovery,
//! registration, the PKCE authorization-code flow, refresh, and the
//! issuer-keyed credential store — lives in `client` behind the
//! `oauth-client` feature.
//!
//! Auth is HTTP-transport-level (the MCP authorization spec): the token rides
//! the `Authorization` header, never `_meta`, and stdio has no auth. So the
//! `ResourceServer` (feature `resource-server`) implements
//! `turbomcp_service::HttpAuthenticator`. Wire it into the HTTP transport with
//! `HttpConfig::with_authenticator`.
//!
//! ```no_run
//! # #[cfg(all(feature = "jwt", feature = "resource-server"))]
//! # {
//! use std::sync::Arc;
//! use turbomcp_auth::{JwtValidator, ResourceMetadata, ResourceServer, StaticJwks};
//!
//! # fn jwks_json() -> &'static str { "{\"keys\":[]}" }
//! let jwks = StaticJwks::from_json(jwks_json()).unwrap();
//! let validator = JwtValidator::new(jwks, "https://mcp.example.com", "https://auth.example.com");
//! let metadata = ResourceMetadata::new(
//!     "https://mcp.example.com",
//!     ["https://auth.example.com"],
//! );
//! let resource_server = Arc::new(ResourceServer::new(
//!     validator,
//!     metadata,
//!     "https://mcp.example.com/.well-known/oauth-protected-resource",
//! ));
//! // HttpConfig::new().with_authenticator(resource_server)
//! # }
//! ```
#![forbid(unsafe_code)]
// docs.rs builds with `--cfg docsrs` on nightly so every feature-gated item
// renders with the feature that unlocks it.
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]

#[cfg(feature = "oauth-client")]
#[cfg_attr(docsrs, doc(cfg(feature = "oauth-client")))]
pub mod client;
#[cfg(feature = "introspection")]
#[cfg_attr(docsrs, doc(cfg(feature = "introspection")))]
pub mod introspection;
#[cfg(feature = "network")]
#[cfg_attr(docsrs, doc(cfg(feature = "network")))]
pub mod network;
#[cfg(feature = "introspection")]
pub use introspection::{ClientAuth, IntrospectionValidator};
#[cfg(feature = "network")]
pub use network::{NetworkPolicy, PolicyHttpClient};

/// The HTTP client this crate's network calls go through, re-exported so a
/// client you build for [`NetworkPolicy`] (your own roots, proxy or client
/// certificate) is the same `reqwest` this crate takes. It is a public
/// dependency: a `reqwest` major is a TurboMCP major.
#[cfg(feature = "network")]
#[cfg_attr(docsrs, doc(cfg(feature = "network")))]
pub use reqwest;
/// The wrapper secrets travel in (tokens, client secrets, the PKCE verifier):
/// wiped from memory when dropped.
pub use zeroize::Zeroizing;
mod error;
#[cfg(feature = "jwt")]
mod jwks;
#[cfg(feature = "jwt")]
mod jwt;
#[cfg(feature = "jwt")]
mod keys;
mod metadata;
#[cfg(feature = "resource-server")]
mod resource_server;
#[cfg(feature = "static-token")]
mod static_token;
mod validator;

pub use error::AuthError;
#[cfg(feature = "jwt")]
#[cfg_attr(docsrs, doc(cfg(feature = "jwt")))]
pub use jwks::{JwkSource, StaticJwks};
#[cfg(feature = "jwt")]
#[cfg_attr(docsrs, doc(cfg(feature = "jwt")))]
pub use jwt::{IssuerValidators, JwtValidator};
#[cfg(all(feature = "jwt", feature = "oauth-client"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "jwt", feature = "oauth-client"))))]
pub use keys::SigningKey;
#[cfg(feature = "jwt")]
#[cfg_attr(docsrs, doc(cfg(feature = "jwt")))]
pub use keys::{Algorithm, VerifyingKey};
pub use metadata::ResourceMetadata;
#[cfg(feature = "resource-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "resource-server")))]
pub use resource_server::ResourceServer;
#[cfg(feature = "resource-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "resource-server")))]
pub use static_token::StaticBearerAuthenticator;
#[cfg(feature = "static-token")]
#[cfg_attr(docsrs, doc(cfg(feature = "static-token")))]
pub use static_token::{StaticToken, StaticTokenValidator};
pub use validator::{AuthPrincipal, BearerValidator, numeric_date_floor};

#[cfg(feature = "http-jwks")]
#[cfg_attr(docsrs, doc(cfg(feature = "http-jwks")))]
pub use jwks::HttpJwks;
