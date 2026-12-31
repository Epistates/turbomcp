//! Consolidated `auth` integration test suite.
#![cfg(feature = "server")]

mod support;

#[cfg(feature = "client-oauth")]
#[path = "auth/client_oauth_facade.rs"]
mod client_oauth_facade;
#[cfg(all(feature = "auth", feature = "http", feature = "client-oauth"))]
#[path = "auth/dpop_session.rs"]
mod dpop_session;
#[cfg(all(feature = "auth", feature = "http", feature = "client-oauth"))]
#[path = "auth/enterprise_session.rs"]
mod enterprise_session;
#[cfg(all(feature = "auth", feature = "http", feature = "client-oauth"))]
#[path = "auth/machine_session.rs"]
mod machine_session;
#[cfg(feature = "client-oauth")]
#[path = "auth/oauth_coordination.rs"]
mod oauth_coordination;
#[cfg(all(feature = "auth", feature = "http", feature = "client"))]
#[path = "auth/tool_step_up.rs"]
mod tool_step_up;
