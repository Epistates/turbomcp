//! # turbomcp-server
//!
//! The server framework: the user-facing traits, the capability router, and the
//! `tower`-shaped dispatcher that connects them to a transport.
//!
//! - [`McpServerCore`] + capability traits ([`WithTools`], …) — what a user
//!   implements. Handlers speak `turbomcp_protocol::neutral` types, never wire
//!   types, so a server is portable across protocol versions.
//! - [`MethodRouter`] — registers the capabilities a server actually implements;
//!   advertised capabilities are *derived* from it, so they can't drift.
//! - [`VersionDispatcher`] — `Service<McpRequest>`: extracts the version,
//!   routes to the typed handler, and serializes the response. All per-version
//!   branching is concentrated here.
//!
//! Both protocol paths are live: the modern `2026-07-28` stateless path and
//! the legacy `2025-11-25` stateful path (`initialize` handshake +
//! [`SessionStore`]; see [`LegacySessionAdapter`] for byte-pipe transports).
//!
//! ## Two kinds of async trait
//!
//! The traits a server *is* ([`McpServerCore`], [`WithTools`], …) use native
//! `async fn` in traits: they are implemented once per server type and
//! monomorphized, so they cost no allocation per call. The seams the
//! framework holds as `dyn` objects, several per server ([`Interceptor`],
//! [`Extension`], [`SessionBackend`], [`TaskBackend`]), use
//! [`async_trait`](https://docs.rs/async-trait), because a native async
//! method can't be called through `dyn` yet. Implement those with
//! [`macro@async_trait`], re-exported here and by the facade.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod adapter;
mod builder;
pub mod bus;
mod catalog;
mod composite;
mod config;
mod context;
mod dispatcher;
mod extension;
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzzing;
mod inflight;
pub mod intercept;
mod logging;
mod masking;
mod mrtr;
mod progress;
mod response;
mod router;
mod runtime;
mod session;
mod subscriptions;
pub mod tags;
mod task_handle;
mod tasks;
mod traits;
mod uri_template;
pub mod visibility;

pub use adapter::LegacySessionAdapter;
/// The attribute the `dyn` seams ([`Interceptor`], [`Extension`],
/// [`SessionBackend`], [`TaskBackend`]) are implemented with.
pub use async_trait::async_trait;
pub use builder::{IntoServerBuilder, ServerBuilder};
pub use bus::{BusError, Change, LocalBus, NotificationBus};
pub use composite::{Composite, CompositeServer};
pub use config::ServerConfig;
pub use context::{
    CallToolContext, CancelledContext, CompleteContext, GetPromptContext, InitializeContext,
    ListPromptsContext, ListResourceTemplatesContext, ListResourcesContext, ListToolsContext,
    ReadResourceContext,
};
pub use dispatcher::{
    CachePolicies, Cancellation, DispatcherSessionTerminator, RootsChangedHandler,
    VersionDispatcher,
};
pub use extension::{
    CallAugmentRequest, CallRunner, Extension, ExtensionRequest, SubscribeOutcome,
};
pub use intercept::Interceptor;
pub use logging::LogSender;
pub use mrtr::{ClientHandle, Elicited};
pub use progress::ProgressReporter;
pub use response::{
    Audio, Image, IntoCallToolResult, IntoGetPromptResult, IntoReadResourceResult, Json, Params,
};
pub use router::{CapabilityFlags, MethodRouter};
pub use runtime::Server;
pub use session::{ExpiredSession, SessionBackend, SessionError, SessionState, SessionStore};
pub use subscriptions::ServerNotifier;
pub use task_handle::{TaskHandle, TaskLink};
pub use tasks::{
    InputWaiter, NewTask, TaskBackend, TaskError, TaskOutcome, TaskOwner, TaskSnapshot, TaskStatus,
    TaskStore, TaskUpdate, spawn_task_work,
};
pub use traits::{McpServerCore, WithCompletions, WithPrompts, WithResources, WithTools};
pub use uri_template::{UriTemplate, UriTemplateError};
pub use visibility::{ComponentKind, Visibility, VisibilityPolicy, VisibleComponent};

/// What the TurboMCP crates share with each other and nobody else. Not public
/// API: it can change in any release, which is safe because the crates require
/// each other at exactly the same version.
#[doc(hidden)]
pub mod __private {
    pub use crate::tasks::quota_key;
}

/// Support items called by `#[server]`-generated code. Not part of the stable
/// Support items called by `#[server]`-generated code. Not part of the stable
/// API — do not depend on it directly.
#[doc(hidden)]
#[path = "macro_support.rs"]
pub mod __macro_support;

#[cfg(test)]
mod tests;
