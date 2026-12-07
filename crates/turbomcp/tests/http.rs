//! Consolidated `http` integration test suite.
#![cfg(all(feature = "server", feature = "http"))]

mod support;

#[cfg(feature = "client")]
#[path = "http/abandoned_calls.rs"]
mod abandoned_calls;
#[cfg(feature = "client")]
#[path = "http/audit_http.rs"]
mod audit_http;
#[cfg(feature = "client")]
#[path = "http/client_bearer_auth.rs"]
mod client_bearer_auth;
#[cfg(feature = "client")]
#[path = "http/client_elicitation_http.rs"]
mod client_elicitation_http;
#[cfg(feature = "client")]
#[path = "http/client_http_failures.rs"]
mod client_http_failures;
#[cfg(feature = "client")]
#[path = "http/client_http_resilience.rs"]
mod client_http_resilience;
#[cfg(feature = "client")]
#[path = "http/client_server_http.rs"]
mod client_server_http;
#[cfg(feature = "client")]
#[path = "http/client_session_expiry.rs"]
mod client_session_expiry;
#[cfg(feature = "client")]
#[path = "http/client_sse_resume.rs"]
mod client_sse_resume;
#[cfg(feature = "client")]
#[path = "http/client_standalone_stream.rs"]
mod client_standalone_stream;
#[path = "http/dual_transport.rs"]
mod dual_transport;
#[path = "http/dual_version.rs"]
mod dual_version;
#[path = "http/elicitation_dual.rs"]
mod elicitation_dual;
#[cfg(feature = "client")]
#[path = "http/http_polling.rs"]
mod http_polling;
#[path = "http/http_serve.rs"]
mod http_serve;
#[cfg(feature = "client")]
#[path = "http/mcp_header.rs"]
mod mcp_header;
#[cfg(all(feature = "client", feature = "websocket"))]
#[path = "http/network_facts.rs"]
mod network_facts;
#[cfg(all(feature = "client", feature = "websocket"))]
#[path = "http/websocket.rs"]
mod websocket;
