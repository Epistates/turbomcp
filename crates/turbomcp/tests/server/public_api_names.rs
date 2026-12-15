//! A name two facade modules share is one item, so glob-importing every
//! module at once compiles and each name means one thing: `everything`
//! fails to compile on an ambiguous name (`ambiguous_glob_reexports`).
//!
//! Four names are each two items, on purpose, the way `std` has an
//! `io::Result` and a `fmt::Result`, and are meant to be written qualified:
//! `client` (the MCP client, `turbomcp::client`, and the OAuth client flow,
//! `turbomcp::auth::client`), `serve` (the raw driver, `turbomcp::serve`, and
//! `turbomcp::testing::serve`), `connect` (`turbomcp::testing::connect`
//! and `turbomcp::proxy::connect`) and `ALL` (`methods::request::ALL` and
//! `methods::notification::ALL`). `everything` names which it means, as a
//! crate that glob-imports both would have to; any other shared name that
//! isn't one item fails it.
#![deny(ambiguous_glob_reexports)]
#![allow(unused_imports)]

pub mod everything {
    pub use turbomcp::prelude::*;
    pub use turbomcp::*;

    pub use turbomcp::bus::*;
    pub use turbomcp::codes::*;
    pub use turbomcp::intercept::*;
    pub use turbomcp::memory::*;
    pub use turbomcp::methods::notification::*;
    pub use turbomcp::methods::request::*;
    pub use turbomcp::methods::*;
    pub use turbomcp::neutral::*;
    pub use turbomcp::scopes::*;
    pub use turbomcp::server_card::*;
    pub use turbomcp::tags::*;
    pub use turbomcp::testing::*;
    pub use turbomcp::tool_transform::*;
    pub use turbomcp::visibility::*;

    #[cfg(feature = "auth")]
    pub use turbomcp::auth::*;
    #[cfg(feature = "client")]
    pub use turbomcp::client::*;
    #[cfg(feature = "ext-tasks")]
    pub use turbomcp::ext_tasks::*;
    #[cfg(feature = "http-server")]
    pub use turbomcp::http::*;
    #[cfg(feature = "proxy")]
    pub use turbomcp::proxy::*;
    #[cfg(feature = "telemetry")]
    pub use turbomcp::telemetry::*;

    // The four names that are two items each.
    #[cfg(feature = "client")]
    pub use turbomcp::client;
    pub use turbomcp::methods::request::ALL;
    pub use turbomcp::serve;
    #[cfg(feature = "client")]
    pub use turbomcp::testing::connect;
}
