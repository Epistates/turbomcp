//! Consolidated `proxy` integration test suite.
#![cfg(all(feature = "server", feature = "client", feature = "proxy"))]

mod support;

#[path = "proxy/core.rs"]
mod core;
#[path = "proxy/proxy_keying.rs"]
mod proxy_keying;
#[path = "proxy/proxy_templates.rs"]
mod proxy_templates;
#[cfg(all(
    feature = "auth",
    feature = "http",
    feature = "client-oauth",
    feature = "proxy"
))]
#[path = "proxy/proxy_token_exchange.rs"]
mod proxy_token_exchange;
#[path = "proxy/proxy_transports.rs"]
mod proxy_transports;
