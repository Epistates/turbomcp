//! [`VersionDispatcher`]: the `tower::Service` that turns a [`JsonRpcMessage`]
//! into a typed handler call and back.
//!
//! It lives here (not in `turbomcp-protocol`, as an early draft of the plan had
//! it) because it is generic over the user's [`McpServerCore`], which sits above
//! the protocol layer — putting it here keeps the dependency graph acyclic while
//! concentrating *all* per-version branching in one place. Above it (RPC
//! middleware) and below it (typed handlers) are version-agnostic.
//!
//! Two dispatch models, three revisions. The modern `2026-07-28` path is
//! stateless (version in each request's `_meta`). The stateful path serves
//! both `2025-06-18` and `2025-11-25`: `initialize` negotiates a version and
//! mints a session (under the [`SessionId`] the transport attaches to the
//! request's extensions), and later requests are dispatched with
//! the session's negotiated client info/capabilities injected into their
//! [`RequestContext`]. The two stateful revisions share this path entirely and
//! differ only in the wire types results widen to — plus the methods
//! `2025-11-25` added, which `2025-06-18` answers `-32601`.
//!
//! Every path converges on the same neutral handlers; only the wire family
//! differs (selected via the private `WireFamily` trait).

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::ServerConfig;
use std::task::{Context, Poll};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tower::Service;

use turbomcp_core::{
    CancellationToken, ConnectionId, Extensions, JsonRpcError, JsonRpcMessage, JsonRpcNotification,
    JsonRpcRequest, JsonRpcResponse, McpError, McpRequest, ProtocolVersion, RequestContext,
    RequestId, SessionId, meta,
};
use turbomcp_protocol::neutral::{CachePolicy, TaskSupport};
use turbomcp_protocol::{methods, version};
use turbomcp_service::ProtocolError;

use crate::extension::{Extension, ExtensionRequest, ServerConfigError};
use crate::inflight::InFlightRegistry;
use crate::mrtr::{PendingRequests, StateSealer};
use crate::router::MethodRouter;
use crate::session::{SessionBackend, SessionError, SessionStore};
use crate::subscriptions::{ServerNotifier, SubscriptionRegistry};
use crate::tasks::{TaskBackend, TaskStore};
use crate::traits::McpServerCore;

mod augment;
mod capability;
#[cfg(fuzzing)]
pub(crate) use capability::{check_header_mirrors, request_binding};
mod handshake;
mod legacy_tasks;
mod listen;
mod params;
mod task_input;

use augment::try_augment_call;
use capability::{DraftWire, Legacy0618Wire, LegacyWire, dispatch_capability, resource_hidden};
use handshake::{discover_response, handle_initialize};
use legacy_tasks::{handle_tasks_method, has_task_field, task_augmented_call};
use listen::handle_subscriptions_listen;
use params::{
    build_context, extract_log_level, legacy_context, parse_set_level_params, parse_uri_param,
};

/// What a client's cancellation (`notifications/cancelled`, or its
/// connection ending) does to the handler serving the request. Either way
/// no response is sent for it, as the spec requires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Cancellation {
    /// The request's token fires (`ctx.base.cancellation`) and the handler
    /// runs on, to stop however it chooses: its cleanup runs, a transaction
    /// it opened can roll back, and what it returns is discarded. It has the
    /// server's cancellation grace to do so (30 s by default,
    /// [`ServerConfig::with_cancellation_grace`](crate::ServerConfig::with_cancellation_grace));
    /// one still running then is dropped at its next `.await`. The default.
    #[default]
    Cooperative,
    /// The handler is dropped at its next `.await` as the token fires:
    /// nothing after that point runs. Frees the most at once, for handlers
    /// whose every `.await` is a safe place to stop.
    Abort,
}

/// The protocol seam for a server: `Service<McpRequest>`.
///
/// Clone is cheap (the server clones per request; the router is shared behind an
/// `Arc`), so the dispatcher composes under per-connection `tower` stacks.
pub struct VersionDispatcher<S> {
    server: S,
    router: Arc<MethodRouter<S>>,
    supported: Arc<[ProtocolVersion]>,
    shared: Shared,
}

impl<S> core::fmt::Debug for VersionDispatcher<S> {
    /// Unbounded in `S`: requiring `Debug` of the user's server type would stop
    /// anything holding a dispatcher from deriving its own.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VersionDispatcher")
            .field("supported", &self.supported)
            .finish_non_exhaustive()
    }
}

/// The dispatcher's shared per-server state behind a single `Arc`, so
/// cloning the dispatcher or spawning a request bumps one refcount instead of
/// a dozen.
#[derive(Clone)]
struct Shared(Arc<SharedInner>);

impl Deref for Shared {
    type Target = SharedInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

struct SharedInner {
    sessions: Arc<dyn SessionBackend>,
    tasks: Option<Arc<dyn TaskBackend>>,
    inflight: Arc<InFlightRegistry>,
    subs: Arc<SubscriptionRegistry>,
    sealer: Arc<StateSealer>,
    /// Admits each `requestState` once, when the server opted in.
    redeemer: Option<Arc<dyn crate::RequestStateRedeemer>>,
    pending: Arc<PendingRequests>,
    /// Sends `2025-11-25` tasks' input requests to their clients.
    task_input: Arc<task_input::TaskInputRelay>,
    /// Registered draft extensions, consulted for `server/discover`
    /// advertisement and modern-path method routing. One `Arc` to keep the
    /// per-request clone cheap.
    extensions: Arc<Vec<Arc<dyn Extension>>>,
    /// Opt-in: treat an elicit key reused with a different shape as an error.
    strict_elicitation_keys: bool,
    /// Per-capability cache defaults (SEP-2549), applied to draft cacheable
    /// results whose handler didn't set a policy.
    cache: CachePolicies,
    /// Opt-in progressive disclosure: which components a given caller may see,
    /// and therefore reach. `None` (the default) shows everything.
    visibility: crate::visibility::Policy,
    validators: Arc<crate::catalog::Validators>,
    /// Observer for `notifications/roots/list_changed`, if one was registered.
    roots_changed: Option<Arc<RootsChangedHandler>>,
    /// Told when each stateful session ends.
    session_observer: Option<Arc<dyn turbomcp_service::SessionObserver>>,
    /// Carries change notifications between replicas, when installed.
    bus: Option<crate::bus::Installed>,
    /// Replace internal errors' text with a logged reference.
    mask_internal_errors: bool,
    /// The most a call may take before it is cancelled and answered with a
    /// timeout. `None`: no limit beyond the client's own.
    call_timeout: Option<std::time::Duration>,
    /// What a client's cancellation does to the handler serving it.
    cancellation: Cancellation,
    /// How long a cooperatively cancelled handler has to stop on its own.
    cancellation_grace: Option<std::time::Duration>,
    /// `2025-11-25` `execution.taskSupport` for a tool that declares none.
    undeclared_tasks: TaskSupport,
    /// The server's identity as `2026-07-28` results carry it; `None` when
    /// they don't.
    server_info: Option<Arc<handshake::ServerInfoMeta>>,
    /// Monotonic counter bumped whenever any session is terminated or expired,
    /// invalidating cached `AdmittedSession` snapshots from racing `DELETE`s.
    termination_epoch: AtomicU64,
}

/// What a server runs when a client's roots change. See
/// [`ServerBuilder::with_roots_changed_handler`](crate::ServerBuilder::with_roots_changed_handler).
pub type RootsChangedHandler = dyn Fn(&RequestContext) + Send + Sync;

/// Per-capability cache defaults (SEP-2549) for the `2026-07-28` wire's
/// `ttlMs`/`cacheScope` fields — one [`CachePolicy`] per cacheable surface
/// (the four `*/list`s, `resources/read`, and `server/discover`). The default
/// is [`CachePolicy::NO_CACHE`] everywhere (private + immediately stale —
/// exactly the pre-configuration behavior). A handler-set policy on a neutral
/// result wins over these defaults. The `2025-11-25` wire has no cache
/// fields, so this configuration is inert there.
///
/// `server/discover` is the one surface where `ttlMs`/`cacheScope` are
/// **required** on the wire, so it always emits a policy; the conservative
/// default merely says "don't reuse me". Raise it only if the discover
/// response really is identical for every caller — capabilities are derived
/// from the impl and so are caller-independent today, but a `public` scope
/// would let a shared proxy serve one tenant's discover to another if that
/// ever stops being true.
///
/// For the common one-knob case a bare [`CachePolicy`] converts into a
/// uniform `CachePolicies`; chain the per-surface setters for granularity:
///
/// ```
/// use std::time::Duration;
/// use turbomcp_protocol::neutral::CachePolicy;
/// use turbomcp_server::CachePolicies;
///
/// let uniform = CachePolicy::public(Duration::from_secs(60));
/// let per_method = CachePolicies::default()
///     .with_tools_list(CachePolicy::private(Duration::from_secs(30)));
/// # let _: CachePolicies = uniform.into();
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePolicies {
    pub(crate) tools_list: CachePolicy,
    pub(crate) resources_list: CachePolicy,
    pub(crate) resource_templates_list: CachePolicy,
    pub(crate) resources_read: CachePolicy,
    pub(crate) prompts_list: CachePolicy,
    pub(crate) discover: CachePolicy,
}

impl CachePolicies {
    /// The same policy for every cacheable surface.
    #[must_use]
    pub fn uniform(policy: CachePolicy) -> Self {
        Self {
            tools_list: policy,
            resources_list: policy,
            resource_templates_list: policy,
            resources_read: policy,
            prompts_list: policy,
            discover: policy,
        }
    }

    /// Set the `tools/list` policy.
    #[must_use]
    pub fn with_tools_list(mut self, policy: CachePolicy) -> Self {
        self.tools_list = policy;
        self
    }

    /// Set the `resources/list` policy.
    #[must_use]
    pub fn with_resources_list(mut self, policy: CachePolicy) -> Self {
        self.resources_list = policy;
        self
    }

    /// Set the `resources/templates/list` policy.
    #[must_use]
    pub fn with_resource_templates_list(mut self, policy: CachePolicy) -> Self {
        self.resource_templates_list = policy;
        self
    }

    /// Set the `resources/read` policy.
    #[must_use]
    pub fn with_resources_read(mut self, policy: CachePolicy) -> Self {
        self.resources_read = policy;
        self
    }

    /// Set the `prompts/list` policy.
    #[must_use]
    pub fn with_prompts_list(mut self, policy: CachePolicy) -> Self {
        self.prompts_list = policy;
        self
    }

    /// Set the `server/discover` policy.
    #[must_use]
    pub fn with_discover(mut self, policy: CachePolicy) -> Self {
        self.discover = policy;
        self
    }
}

impl Default for CachePolicies {
    fn default() -> Self {
        Self::uniform(CachePolicy::NO_CACHE)
    }
}

impl From<CachePolicy> for CachePolicies {
    fn from(policy: CachePolicy) -> Self {
        Self::uniform(policy)
    }
}

impl Shared {
    /// How long a cancelled handler may go on before it is dropped: none
    /// under [`Cancellation::Abort`].
    fn handler_grace(&self) -> Option<std::time::Duration> {
        match self.cancellation {
            Cancellation::Abort => Some(std::time::Duration::ZERO),
            Cancellation::Cooperative => self.cancellation_grace,
        }
    }

    /// Reclaim every idle-expired session and tear down its legacy
    /// subscription routes in one place (the session store and the
    /// subscription registry don't know about each other). Called
    /// opportunistically at `initialize`, where new sessions are minted — a
    /// natural, cheap point to bound stale-session growth without a background
    /// task. A store with no idle timeout sweeps nothing.
    async fn sweep_idle_sessions(&self) {
        let expired = match self.sessions.sweep_expired().await {
            Ok(expired) => expired,
            Err(e) => {
                tracing::warn!(error = %e, "could not sweep expired sessions");
                return;
            }
        };
        if !expired.is_empty() {
            self.termination_epoch.fetch_add(1, Ordering::AcqRel);
        }
        for expired in expired {
            let id = expired.id.as_str();
            self.inflight.cancel_scope(id);
            self.subs.legacy_remove(id);
            if let Some(tasks) = &self.tasks {
                tasks.end_session(&SessionId::new(id)).await;
            }
            if let Some(state) = &expired.state {
                self.session_ended(id, state, turbomcp_service::SessionEndReason::Expired);
            }
        }
    }

    fn session_started(&self, id: &str, state: &crate::SessionState) {
        if let Some(observer) = &self.session_observer {
            observer.session_started(&turbomcp_service::StartedSession::new(
                id,
                &state.version,
                &state.client_info,
            ));
        }
    }

    fn session_ended(
        &self,
        id: &str,
        state: &crate::SessionState,
        reason: turbomcp_service::SessionEndReason,
    ) {
        if let Some(observer) = &self.session_observer {
            observer.session_ended(
                &turbomcp_service::EndedSession::new(id, state.age(), &state.version, reason)
                    .with_network_protocol_name(state.network_protocol.as_deref()),
            );
        }
    }

    /// Terminate one session: drop its state and its legacy subscription
    /// routes. Returns whether the session existed. Backs explicit `DELETE`
    /// session termination. A store that fails to delete it leaves its routes
    /// in place, since the session may well still exist.
    async fn terminate_session(
        &self,
        session: &SessionId,
        reason: turbomcp_service::SessionEndReason,
    ) -> Result<bool, SessionError> {
        let ended = self.sessions.remove(session).await?;
        let id = session.as_str();
        if let Some(state) = &ended {
            self.session_ended(id, state, reason);
        }
        let existed = ended.is_some();
        self.termination_epoch.fetch_add(1, Ordering::AcqRel);
        self.inflight.cancel_scope(id);
        self.subs.legacy_remove(id);
        // Nothing can ask about the session's tasks any more, so they are
        // cancelled and released rather than holding capacity until their TTL.
        if let Some(tasks) = &self.tasks {
            tasks.end_session(session).await;
        }
        Ok(existed)
    }
}

/// The [`SessionTerminator`](turbomcp_service::SessionTerminator) handle returned by
/// [`VersionDispatcher::session_terminator`]: shares the dispatcher's stores so
/// `DELETE` drops the session state and its subscription routes together.
#[derive(Clone)]
pub struct DispatcherSessionTerminator {
    shared: Shared,
}

impl core::fmt::Debug for DispatcherSessionTerminator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DispatcherSessionTerminator")
            .finish_non_exhaustive()
    }
}

impl turbomcp_service::SessionTerminator for DispatcherSessionTerminator {
    fn owns<'a>(
        &'a self,
        session_id: &'a SessionId,
        owner: Option<&'a str>,
    ) -> turbomcp_service::TerminateFuture<'a> {
        Box::pin(async move {
            // Single backend round trip: verifies owner without refreshing on
            // mismatch, and refreshes the idle clock on match.
            Ok(self
                .shared
                .sessions
                .admit(session_id, owner)
                .await?
                .is_some())
        })
    }
    fn terminate<'a>(
        &'a self,
        session_id: &'a SessionId,
        owner: Option<&'a str>,
    ) -> turbomcp_service::TerminateFuture<'a> {
        Box::pin(async move {
            if !self.owns(session_id, owner).await? {
                return Ok(false);
            }
            Ok(self
                .shared
                .terminate_session(session_id, turbomcp_service::SessionEndReason::Terminated)
                .await?)
        })
    }
    /// Single-round-trip ownership verification and state read, carried on the
    /// request as an `AdmittedSession` so dispatch avoids repeating the lookup.
    fn admit<'a>(
        &'a self,
        session_id: &'a SessionId,
        owner: Option<&'a str>,
    ) -> turbomcp_service::SessionAdmitFuture<'a> {
        Box::pin(async move {
            let admit_epoch = self.shared.termination_epoch.load(Ordering::Acquire);
            let Some(state) = self.shared.sessions.admit(session_id, owner).await? else {
                return Ok(None);
            };
            let mut view = turbomcp_service::SessionView::new(Some(state.version.clone()));
            view.extensions.insert(AdmittedSession {
                id: session_id.clone(),
                state,
                admit_epoch,
            });
            Ok(Some(view))
        })
    }
}

/// A session as the transport's [`admit`](turbomcp_service::SessionTerminator::admit)
/// read it, carried on the request so the request doesn't read it again.
/// Only this crate can make one, so a request can't claim a session it
/// wasn't admitted on.
#[derive(Debug)]
pub(crate) struct AdmittedSession {
    pub(crate) id: SessionId,
    pub(crate) state: Arc<crate::session::SessionState>,
    pub(crate) admit_epoch: u64,
}

/// Ends one connection's stateful session once the connection is gone: the
/// trusted, owner-free counterpart to [`DispatcherSessionTerminator`], held by
/// the [`LegacySessionAdapter`](crate::LegacySessionAdapter) the runtime
/// builds for each stdio or WebSocket connection.
#[derive(Clone)]
pub(crate) struct SessionEnd {
    shared: Shared,
}

impl SessionEnd {
    /// Tear down session `id`, ended for `reason`, in the background: called
    /// from `Drop`, which can't wait. Outside a runtime (a test dropping an
    /// adapter on a plain thread) there is nothing to run it on, and nothing
    /// is left to leak.
    pub(crate) fn end(self, id: String, reason: turbomcp_service::SessionEndReason) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(e) = self
                    .shared
                    .terminate_session(&SessionId::new(id), reason)
                    .await
                {
                    tracing::warn!(error = %e, "could not end a closed connection's session");
                }
            });
        }
    }
}

impl<S: Clone> Clone for VersionDispatcher<S> {
    fn clone(&self) -> Self {
        Self {
            server: self.server.clone(),
            router: Arc::clone(&self.router),
            supported: self.supported.clone(),
            shared: self.shared.clone(),
        }
    }
}

impl<S: McpServerCore> VersionDispatcher<S> {
    /// The revisions this dispatcher accepts, narrowed by
    /// `#[server(protocols(…))]` from the build's full set.
    ///
    /// The HTTP transport needs it: "if the server receives a request with an
    /// invalid **or unsupported** `MCP-Protocol-Version`, it MUST respond with
    /// `400 Bad Request`" — and what counts as unsupported is this server's
    /// list, not the crate constant.
    #[must_use]
    pub fn supported_versions(&self) -> &[ProtocolVersion] {
        &self.supported
    }

    /// The server's `serverInfo`, as the handshake reports it.
    #[must_use]
    pub fn server_info(&self) -> turbomcp_core::Implementation {
        self.server.server_info()
    }

    /// A dispatcher for `server` with `router`'s registered capabilities and
    /// the default [`ServerConfig`]. The accepted versions are
    /// [`McpServerCore::supported_versions`].
    #[must_use]
    pub fn new(server: S, router: MethodRouter<S>) -> Self {
        Self::with_config(server, router, ServerConfig::default())
    }

    /// A dispatcher for `server` with `router`'s registered capabilities,
    /// set up as `config` says. (`ServerBuilder` makes one of these; this is
    /// for assembling a dispatcher by hand.)
    ///
    /// # Panics
    /// When the configuration is invalid, exactly as
    /// [`ServerBuilder::build`](crate::ServerBuilder::build) does. Use
    /// [`try_with_config`](Self::try_with_config) to handle it instead.
    #[must_use]
    pub fn with_config(server: S, router: MethodRouter<S>, config: ServerConfig) -> Self {
        match Self::try_with_config(server, router, config) {
            Ok(dispatcher) => dispatcher,
            Err(error) => panic!("invalid server configuration: {error}"),
        }
    }

    /// A dispatcher for `server` with `router`'s registered capabilities,
    /// set up as `config` says, after validating the configuration as a whole.
    ///
    /// This is the fallible form of [`with_config`](Self::with_config): an
    /// extension that collides with the core, another extension, or the
    /// revisions this server accepts is reported before any request is served.
    ///
    /// # Errors
    /// The first [`ServerConfigError`] found, in registration order.
    pub fn try_with_config(
        server: S,
        router: MethodRouter<S>,
        config: ServerConfig,
    ) -> Result<Self, ServerConfigError> {
        crate::extension::validate_extensions(&config.extensions, server.supported_versions())?;
        let supported: Arc<[ProtocolVersion]> = server.supported_versions().into();
        let pending = Arc::new(PendingRequests::with_timeout(config.inline_request_timeout));
        let router = Arc::new(router);
        // The server hears when a subscriber starts watching a resource and
        // when it stops (`WithResources::watch_resource`), however many of
        // its sessions' subscriptions and listen streams come and go in
        // between.
        let subs = Arc::new(SubscriptionRegistry::default());
        if router.has_resources() {
            let (watching, hooks) = (server.clone(), Arc::clone(&router));
            subs.set_watcher(crate::subscriptions::Watcher::new(Arc::new(move |event| {
                hooks.dispatch_watch(watching.clone(), event)
            })));
        }
        // A custom backend keeps its own eviction policy, so the idle timeout
        // configures only the bundled store.
        let sessions: Arc<dyn SessionBackend> = match config.session_backend {
            Some(backend) => {
                subs.set_route_capacity(backend.capacity().unwrap_or(0));
                backend
            }
            None => Arc::new(match config.session_idle_timeout {
                Some(timeout) => SessionStore::with_capacity(SessionStore::DEFAULT_CAPACITY)
                    .with_idle_timeout(Some(timeout)),
                None => SessionStore::default(),
            }),
        };
        let tasks = match (config.task_backend, config.tasks) {
            (Some(backend), _) => Some(backend),
            (None, true) => Some(Arc::new(TaskStore::default()) as Arc<dyn TaskBackend>),
            (None, false) => None,
        };
        let mut sealer = match &config.state_keys {
            Some((current, previous)) => {
                StateSealer::from_keys(**current, previous.iter().map(|k| **k))
            }
            None => StateSealer::new(),
        };
        if let Some(limit) = config.request_state_limit {
            sealer = sealer.with_limit(limit);
        }
        if let Some(ttl) = config.request_state_ttl {
            sealer = sealer.with_ttl(ttl);
        }
        let validators = match config.schema_cache_capacity {
            Some(capacity) => crate::catalog::Validators::with_capacity(capacity),
            None => crate::catalog::Validators::with_capacity(crate::catalog::DEFAULT_SCHEMA_CACHE),
        };
        // Observers accumulate: each one added is told.
        let session_observer = match config.session_observers.len() {
            0 => None,
            1 => config.session_observers.into_iter().next(),
            _ => Some(
                Arc::new(crate::builder::SessionObservers(config.session_observers))
                    as Arc<dyn turbomcp_service::SessionObserver>,
            ),
        };
        let dispatcher = Self {
            server,
            router,
            supported,
            shared: Shared(Arc::new(SharedInner {
                sessions,
                tasks,
                inflight: Arc::new(InFlightRegistry::default()),
                subs,
                sealer: Arc::new(sealer),
                redeemer: config.request_state_redeemer,
                task_input: Arc::new(task_input::TaskInputRelay::new(Arc::clone(&pending))),
                pending,
                extensions: Arc::new(config.extensions),
                strict_elicitation_keys: config.strict_elicitation_keys,
                cache: config.cache,
                visibility: config.visibility,
                validators: Arc::new(validators),
                roots_changed: config.roots_changed,
                session_observer,
                bus: config.bus.map(crate::bus::Installed::new),
                mask_internal_errors: config.mask_internal_errors,
                call_timeout: config.call_timeout,
                cancellation: config.cancellation,
                cancellation_grace: config.cancellation_grace,
                undeclared_tasks: config.undeclared_tasks,
                server_info: config.server_info_meta.then(Arc::default),
                termination_epoch: AtomicU64::new(0),
            })),
        };
        dispatcher.warn_on_public_per_caller_results();
        Ok(dispatcher)
    }

    /// A visibility policy makes lists and reads a function of the caller,
    /// and a `public` cache scope lets a shared cache hand one caller's
    /// answer to another ("Servers MUST NOT rely on cacheScope alone").
    fn warn_on_public_per_caller_results(&self) {
        if self.shared.visibility.is_none() {
            return;
        }
        let c = &self.shared.cache;
        let public = [
            ("tools/list", c.tools_list),
            ("resources/list", c.resources_list),
            ("resources/templates/list", c.resource_templates_list),
            ("resources/read", c.resources_read),
            ("prompts/list", c.prompts_list),
        ]
        .into_iter()
        .filter(|(_, p)| p.scope == turbomcp_protocol::neutral::CacheScope::Public)
        .map(|(m, _)| m)
        .collect::<Vec<_>>();
        if !public.is_empty() {
            tracing::warn!(
                ?public,
                "a public cache policy beside a visibility policy: a shared cache may serve \
                 one caller's filtered result to another; use a private scope for these"
            );
        }
    }

    /// A cloneable handle for publishing change notifications
    /// (`*_list_changed`, `resources/updated`) to every live subscription.
    #[must_use]
    pub fn notifier(&self) -> ServerNotifier {
        ServerNotifier::new(
            Arc::clone(&self.shared.subs),
            self.advertised_lists(),
            self.shared.bus.clone(),
        )
    }

    /// Which list capabilities this server has, by `ListChangedKind` slot.
    fn advertised_lists(&self) -> [bool; 3] {
        let flags = self.router.capability_flags(&self.server);
        [
            flags.tools_list_changed,
            flags.resources_list_changed,
            flags.prompts_list_changed,
        ]
    }

    /// A [`SessionTerminator`](turbomcp_service::SessionTerminator) handle for
    /// the HTTP transport: hand it to `HttpConfig::with_session_terminator` so a
    /// client `DELETE` ends its `2025-11-25` session (dropping the session state
    /// and its subscription routes). Without it, `DELETE` answers `405` (the
    /// spec permits refusing).
    #[must_use]
    pub fn session_terminator(&self) -> DispatcherSessionTerminator {
        DispatcherSessionTerminator {
            shared: self.shared.clone(),
        }
    }

    /// What ends a connection's session when the connection closes.
    pub(crate) fn session_end(&self) -> SessionEnd {
        SessionEnd {
            shared: self.shared.clone(),
        }
    }

    /// End the live `subscriptions/listen` subscriptions of `connection`, or
    /// of every connection for `None`, at graceful shutdown, answering each
    /// listen request with the frozen `2026-07-28` `SubscriptionsListenResult`
    /// envelope before forgetting it. Best-effort: a connection that is
    /// already gone gets nothing, which the spec allows (an abrupt close
    /// carries no response). The runtime
    /// ([`Server::serve`](crate::Server::serve)) calls it at shutdown, before
    /// any transport drains.
    pub async fn close_subscriptions(&self, connection: Option<&turbomcp_core::ConnectionId>) {
        self.shared
            .subs
            .close_all(connection.map(turbomcp_core::ConnectionId::as_str))
            .await;
    }

    /// Dispatch a single inbound request or notification directly without a
    /// long-lived transport driver — for serverless, Lambda, queue-worker, or
    /// other bring-your-own-transport embeddings.
    ///
    /// Accepts an [`McpRequest`], [`JsonRpcMessage`], [`JsonRpcRequest`], or
    /// [`JsonRpcNotification`] (via `Into<McpRequest>`). Handler panics are
    /// caught and converted into a JSON-RPC `-32603` internal error response
    /// (or swallowed for notifications).
    ///
    /// # Errors
    /// Propagates transport-boundary [`ProtocolError`]s (such as an unknown
    /// session or session-backend outage).
    pub async fn dispatch_one(
        &self,
        request: impl Into<McpRequest>,
    ) -> Result<Option<JsonRpcMessage>, ProtocolError> {
        let mut svc = self.clone();
        svc.call(request.into()).await
    }
}

impl<S: McpServerCore> Service<McpRequest> for VersionDispatcher<S> {
    type Response = Option<JsonRpcMessage>;
    type Error = ProtocolError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Always ready: backpressure is the serving runtime's (its bounded
        // in-flight window and the per-connection writer).
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: McpRequest) -> Self::Future {
        let McpRequest {
            message: msg,
            extensions: mut ext,
        } = request;
        let mask = self.shared.mask_internal_errors;
        if mask {
            ext.insert(crate::masking::MaskInternalErrors);
        }
        // The bus's changes reach this replica's subscriptions from the first
        // request on (a no-op once started).
        if let Some(bus) = &self.shared.bus {
            bus.start(&self.shared.subs, self.advertised_lists());
        }
        let server = self.server.clone();
        let router = Arc::clone(&self.router);
        let supported = self.supported.clone();
        let shared = self.shared.clone();
        // Track the request for `notifications/cancelled` *now*, not on the
        // future's first poll. Drivers call in arrival order but poll in
        // whatever order the runtime picks, and tokio runs the most recently
        // spawned task first: a cancel written right behind its request used
        // to run before the request had registered, found nothing, and the
        // request ran to completion and answered anyway. The scope is
        // whichever the transport identified; see [`cancel_scope`] for why
        // that is the session where there is one.
        let tracked = match &msg {
            // MCP lifecycle spec: "The initialize request MUST NOT be cancelled
            // by clients." Skip registering `initialize` in `inflight` so a
            // `notifications/cancelled` targeting it cannot cancel the handshake.
            JsonRpcMessage::Request(req) if req.method != methods::request::INITIALIZE => {
                // A child of the connection's own: when the peer hangs up,
                // every call it left in flight stops with it.
                let cancel = ext
                    .get::<turbomcp_core::ConnectionClosed>()
                    .map_or_else(CancellationToken::new, |closed| closed.0.child_token());
                let guard = match cancel_scope(&ext) {
                    Some(scope) => match shared.inflight.register(scope, &req.id, cancel.clone()) {
                        Some(guard) => Some(guard),
                        None => {
                            let reply = error_response(
                                req.id.clone(),
                                &McpError::invalid_request(
                                    "a request with this id is already in flight",
                                ),
                            );
                            return Box::pin(async move { Ok(Some(reply)) });
                        }
                    },
                    None => None,
                };
                Some((cancel, guard))
            }
            _ => None,
        };
        let reply_id = match &msg {
            JsonRpcMessage::Request(r) => Some(r.id.clone()),
            _ => None,
        };
        Box::pin(async move {
            let reply = match futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                handle(server, router, supported, shared, msg, ext, tracked),
            ))
            .await
            {
                Ok(outcome) => outcome,
                Err(payload) => {
                    let detail = panic_detail(&*payload);
                    match reply_id {
                        Some(id) => {
                            tracing::error!(
                                panic = detail,
                                request_id = ?id,
                                "handler panicked; answering -32603"
                            );
                            let error = JsonRpcError {
                                code: turbomcp_core::codes::INTERNAL_ERROR,
                                message: "internal error: handler panicked".to_owned(),
                                data: None,
                            };
                            Ok(Some(JsonRpcResponse::error(id, error).into()))
                        }
                        None => {
                            tracing::error!(panic = detail, "handler panicked on a notification");
                            Ok(None)
                        }
                    }
                }
            };
            if mask {
                // Every internal error this dispatcher answers, whichever path
                // produced it, passes here on its way out.
                return reply.map(|reply| reply.map(crate::masking::mask_response));
            }
            reply
        })
    }
}

/// Distinguish session termination (`DELETE` / expiry) from client
/// `notifications/cancelled` when a request's cancellation token fires.
fn cancellation_outcome(
    guard: &Option<crate::inflight::InFlightGuard>,
    session: Option<&SessionId>,
) -> Result<Option<JsonRpcMessage>, ProtocolError> {
    if guard
        .as_ref()
        .is_some_and(crate::inflight::InFlightGuard::is_session_terminated)
        && let Some(sid) = session
    {
        return Err(ProtocolError::UnknownSession(sid.as_str().to_owned()));
    }
    Ok(None)
}

async fn handle<S: McpServerCore>(
    server: S,
    router: Arc<MethodRouter<S>>,
    supported: Arc<[ProtocolVersion]>,
    shared: Shared,
    msg: JsonRpcMessage,
    ext: Extensions,
    tracked: Option<(CancellationToken, Option<crate::inflight::InFlightGuard>)>,
) -> Result<Option<JsonRpcMessage>, ProtocolError> {
    match msg {
        JsonRpcMessage::Request(req) => {
            // Registered in `call`; held until the request finishes.
            let (cancel, guard) = tracked.unwrap_or_default();
            let session_for_cancel = ext.get::<SessionId>().cloned();

            // `subscriptions/listen` is the one MCP request with no JSON-RPC
            // response: its stream begins with an acknowledged *notification*
            // via the connection's writer, so it can't share `handle_request`'s
            // always-respond contract.
            if req.method == methods::request::SUBSCRIPTIONS_LISTEN {
                return Box::pin(handle_subscriptions_listen(
                    &server, &router, &supported, &shared, &req, &ext, &cancel,
                ))
                .await;
            }

            if cancel.is_cancelled() {
                return cancellation_outcome(&guard, session_for_cancel.as_ref());
            }

            // "Servers SHOULD identify themselves in each result's `_meta`"
            // on the stateless wire, which has no `initialize` result to say
            // it once in.
            let route = classify_version(req.params.as_ref(), &supported);
            let identity = shared
                .server_info
                .as_ref()
                .filter(|_| matches!(route, VersionRoute::Modern))
                .cloned()
                .map(|meta| (meta, server.server_info()));
            // Everything the handler sends on the request's behalf (progress,
            // logs) stops when it is answered: see `RequestLifetime`.
            let (lifetime, _ended) = crate::subscriptions::RequestLifetime::start();
            let mut ext = ext.with(lifetime);
            // A handshake abandoned after it made its session (its call timed
            // out, or its client hung up, as it finished) leaves a session no
            // client was told the id of; see `handshake::abandon`.
            let mut abandoned_handshake = (req.method == methods::request::INITIALIZE)
                .then(|| session_for_cancel.clone())
                .flatten()
                .map(|session| (session, shared.clone()));
            // Stopped while the call waits on its client: see `clock`.
            let clock = shared.call_timeout.map(crate::clock::CallClock::start);
            if let Some(clock) = &clock {
                ext.insert(clock.clone());
            }
            // Freeze per-request entries so every `ext.clone()` / `ctx.clone()`
            // during dispatch is a zero-allocation `Arc::clone`.
            ext.freeze();
            let abort_on_cancel = shared.cancellation == Cancellation::Abort;
            let admission = ext.get::<turbomcp_service::spi::Admission>().cloned();
            let grace = shared.cancellation_grace;
            let id = req.id.clone();
            let call = {
                let cancel = cancel.clone();
                async move {
                    handle_request(
                        server, &router, &supported, &shared, req, &ext, cancel, route,
                    )
                    .await
                }
            };
            let mut call = Box::pin(call);
            let out = if let Poll::Ready(out) = futures::poll!(call.as_mut()) {
                out
            } else {
                let pending = if abort_on_cancel {
                    await_abort_pending(
                        call,
                        &cancel,
                        clock.as_ref(),
                        abandoned_handshake.take(),
                        &guard,
                        session_for_cancel.as_ref(),
                        id,
                    )
                    .await
                } else {
                    await_cooperative_pending(
                        call,
                        &cancel,
                        clock.as_ref(),
                        grace,
                        admission,
                        abandoned_handshake.take(),
                        &guard,
                        session_for_cancel.as_ref(),
                        id,
                    )
                    .await
                };
                match pending {
                    PendingOutcome::Answered(out) => out,
                    PendingOutcome::Early(result) => return result,
                }
            };
            if cancel.is_cancelled() {
                if let Some((session, shared_for_handshake)) = abandoned_handshake {
                    Box::pin(handshake::abandon(&shared_for_handshake, &session)).await;
                }
                return cancellation_outcome(&guard, session_for_cancel.as_ref());
            }
            let mut out = out?;
            if let Some(identity) = identity.and_then(|(meta, i)| meta.render(i)) {
                handshake::stamp_server_info(&mut out, identity);
            }
            Ok(Some(out))
        }
        JsonRpcMessage::Notification(n) => {
            Box::pin(handle_notification(&server, &shared, &n, &ext)).await;
            Ok(None)
        }
        JsonRpcMessage::Response(resp) => {
            // Verify session ownership before routing a client→server response
            // so another principal cannot forge an answer to someone else's
            // pending inline bidi request.
            if let Some(sid) = ext.get::<SessionId>() {
                let caller = ext
                    .get::<turbomcp_core::Identity>()
                    .and_then(turbomcp_core::Identity::principal_key);
                if let Ok(Some((owner, _))) = shared.sessions.peek_owner_and_version(sid).await
                    && owner != caller
                {
                    tracing::warn!("ignoring client->server response from non-owner principal");
                    return Ok(None);
                }
            }
            // A client→server response answers a server-initiated inline bidi
            // request (legacy elicitation/sampling/roots): route it to the
            // awaiting handler. Unsolicited responses are ignored.
            let from: Vec<&str> = [session_id(&ext), connection_id(&ext)]
                .into_iter()
                .flatten()
                .collect();
            let principal = ext
                .get::<turbomcp_core::Identity>()
                .and_then(turbomcp_core::Identity::principal_key);
            if !shared
                .pending
                .complete_for(resp, &from, principal.as_deref())
            {
                tracing::debug!("ignoring unsolicited client->server response");
            }
            Ok(None)
        }
    }
}

#[derive(Deserialize)]
struct RawCancelledParams {
    #[serde(rename = "requestId")]
    request_id: RequestId,
    #[serde(default)]
    reason: Option<String>,
}

async fn handle_notification<S: McpServerCore>(
    server: &S,
    shared: &Shared,
    n: &JsonRpcNotification,
    ext: &Extensions,
) {
    // When a stateful session id is attached, verify that the caller owns the
    // session before acting on notifications (`notifications/cancelled`,
    // `notifications/initialized`, `notifications/roots/list_changed`).
    if let Some(sid) = ext.get::<SessionId>() {
        let caller = ext
            .get::<turbomcp_core::Identity>()
            .and_then(turbomcp_core::Identity::principal_key);
        if let Ok(Some((owner, _))) = shared.sessions.peek_owner_and_version(sid).await
            && owner != caller
        {
            tracing::warn!(
                method = n.method.as_str(),
                "ignoring notification from non-owner principal"
            );
            return;
        }
    }
    let (inflight, subs) = (&shared.inflight, &shared.subs);
    match n.method.as_str() {
        methods::notification::CANCELLED => {
            // Fire-and-forget per spec: malformed params, unknown ids, and
            // already-finished requests are all silently ignored.
            let Some(scope) = cancel_scope(ext) else {
                tracing::debug!("notifications/cancelled without a scope; ignored");
                return;
            };
            let Some(parsed) = n
                .params
                .as_ref()
                .and_then(|p| RawCancelledParams::deserialize(p).ok())
            else {
                tracing::debug!("malformed notifications/cancelled; ignored");
                return;
            };
            // The id may name an in-flight request *or* a live subscription
            // (cancelling the `subscriptions/listen` request id is how a
            // stdio client closes its stream).
            let fired = inflight.cancel(scope, &parsed.request_id);
            if fired {
                server.on_cancelled(
                    &crate::CancelledContext::new(notification_context(n, ext)),
                    &parsed.request_id,
                    parsed.reason.as_deref(),
                );
            }
            // Subscriptions stay connection-scoped: a `subscriptions/listen`
            // stream belongs to the connection it was opened on, and the draft
            // has no session to widen to.
            let unsubscribed =
                connection_id(ext).is_some_and(|conn| subs.remove(conn, &parsed.request_id));
            // Extensions keep subscriptions of their own on the same id; they
            // outlived the cancel, and kept pushing on a stream the client had
            // closed.
            if let Some(conn) = ext.get::<ConnectionId>() {
                for extension in shared.extensions.iter() {
                    extension.on_unsubscribe(conn, &parsed.request_id);
                }
            }
            tracing::debug!(
                request_id = ?parsed.request_id,
                reason = parsed.reason.as_deref().unwrap_or(""),
                fired,
                unsubscribed,
                "notifications/cancelled"
            );
        }
        methods::notification::INITIALIZED => {
            if let Some(sid) = ext.get::<SessionId>() {
                let _ = shared
                    .sessions
                    .update(sid, &|state| state.initialized = true)
                    .await;
                // Refresh the delivery route `initialize` recorded: its
                // handles came before the version was settled, so what the
                // server sends through them couldn't say which revision it
                // is. This notification's handles can.
                subs.legacy_touch(sid.as_str(), ext);
            }
            tracing::debug!("received notifications/initialized");
        }
        // The one list-changed notification that travels client→server. It was
        // logged and dropped: a server could learn the client's roots, cache
        // them, and never hear that they moved — which is the entire purpose
        // of `roots.listChanged`, and the reason a client declares it.
        // `2026-07-28` removed it (roots ride each request there): on that
        // wire it is an unknown notification, like the removed requests.
        methods::notification::ROOTS_LIST_CHANGED
            if version::request_protocol_version(n.params.as_ref())
                .is_some_and(|v| !v.is_stateful()) =>
        {
            tracing::debug!("roots/list_changed on the stateless wire; ignored");
        }
        methods::notification::ROOTS_LIST_CHANGED => match &shared.roots_changed {
            Some(handler) => handler(&notification_context(n, ext)),
            None => tracing::debug!("roots changed, but no observer is registered"),
        },
        other => tracing::debug!(method = other, "unhandled notification"),
    }
}

/// The [`RequestContext`] a notification carries: identity and trace context
/// from its `_meta`, so an observer can tell *which* client's roots moved.
fn notification_context(n: &JsonRpcNotification, ext: &Extensions) -> RequestContext {
    build_context(
        &JsonRpcRequest::new(RequestId::from(0i64), n.method.clone(), n.params.clone()),
        ext,
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_request<S: McpServerCore>(
    server: S,
    router: &MethodRouter<S>,
    supported: &[ProtocolVersion],
    shared: &Shared,
    req: JsonRpcRequest,
    ext: &Extensions,
    cancel: CancellationToken,
    route: VersionRoute,
) -> Result<JsonRpcMessage, ProtocolError> {
    // The fields this path needs; `sealer`/`pending` flow on into
    // `dispatch_capability` via `shared`.
    let SharedInner {
        sessions,
        tasks,
        subs,
        ..
    } = &**shared;
    let id = req.id.clone();
    let method = req.method.as_str();

    // Extension-owned methods go to the extension that speaks the
    // request's revision. When the extension requires client declaration
    // (`requires_client_declaration() == true`, e.g. SEP-2663 Tasks), the
    // client must have declared it (per request on the stateless wire, in
    // `initialize` on a session). A revision no extension speaks falls through
    // to the built-ins below (`2025-11-25`'s core `tasks/*`, where the Tasks
    // extension speaks only `2026-07-28`).
    if !shared.extensions.is_empty()
        && matches!(route, VersionRoute::Modern | VersionRoute::Legacy(_))
        && let Some(version) = version::request_protocol_version(req.params.as_ref())
        && let Some(extension) = shared
            .extensions
            .iter()
            .find(|e| e.methods().contains(&method) && e.protocol_versions().contains(&version))
            .cloned()
    {
        return Box::pin(async move {
            let mut ctx = if matches!(route, VersionRoute::Legacy(_)) {
                match legacy_context(shared, &req, ext).await? {
                    Ok(ctx) => ctx,
                    Err(response) => return Ok(response),
                }
            } else {
                build_context(&req, ext)
            };
            ctx.cancellation = cancel;
            if matches!(route, VersionRoute::Legacy(_))
                && let Some(sid) = session_id(ext)
            {
                subs.legacy_touch(sid, ext);
            }
            if extension.requires_client_declaration() && !ctx.supports_extension(extension.id()) {
                // "Servers MUST return this error [-32021] for non-declaring
                // clients issuing `tasks/get`, `tasks/update`, and `tasks/cancel`
                // requests." `-32601` (a 404 over HTTP) told a client that forgot
                // to re-declare on this request that the server had no Tasks at
                // all; this names what to declare.
                return Ok(missing_capability_response(
                    id,
                    &ctx.protocol_version,
                    extension.id(),
                ));
            }
            Ok(extension
                .dispatch(ExtensionRequest {
                    request: req,
                    context: ctx,
                })
                .await)
        })
        .await;
    }

    // A method the stateless wire removed is unknown *on that wire*, however
    // well we could answer it. Checked before the dispatch table so the two
    // methods that skip version routing (`initialize`, `ping`) are covered too.
    if REMOVED_IN_STATELESS.contains(&method)
        && version::request_protocol_version(req.params.as_ref()).is_some_and(|v| v.is_stateless())
    {
        return Ok(error_response(id, &McpError::method_not_found(method)));
    }

    match method {
        // `server/discover` exists only on the stateless wire, so it carries
        // that wire's request envelope (SEP-2575) — including on the very
        // first call, where the client states the version it intends to use
        // and the reply tells it what is actually served.
        methods::request::DISCOVER => {
            // A server that serves no stateless revision is, to a probing
            // client, a legacy server, and a legacy server does not know this
            // method. That `-32601` is exactly what the stdio fallback keys on;
            // answering with a `DiscoverResult` instead stranded dual-era
            // clients that only fall back on an error.
            if !supported.iter().any(ProtocolVersion::is_stateless) {
                return Ok(error_response(id, &McpError::method_not_found(method)));
            }
            if let Some(field) = meta::missing_request_envelope_field(req.params.as_ref()) {
                return Ok(invalid_envelope(id, field, supported));
            }
            // "If the server does not implement the requested version … it
            // MUST respond with an `UnsupportedProtocolVersionError`." Only a
            // stateless revision is implemented through this method.
            if let Some(requested) = version::request_protocol_version(req.params.as_ref())
                && !(requested.is_stateless() && supported.contains(&requested))
            {
                return Ok(unsupported_version(
                    id,
                    Some(requested.as_str().to_owned()),
                    supported,
                ));
            }
            Ok(discover_response(
                id,
                &server,
                router,
                supported,
                &shared.extensions,
                shared.cache.discover,
            ))
        }
        methods::request::PING => {
            if !supported.iter().any(ProtocolVersion::is_stateful) {
                return Ok(error_response(id, &McpError::method_not_found(method)));
            }
            // If the transport attached a session id, verify it exists and
            // belongs to the caller (never answer ping for another principal's
            // or an expired session).
            if ext.get::<SessionId>().is_some()
                && let Err(response) = legacy_context(shared, &req, ext).await?
            {
                return Ok(response);
            }
            Ok(JsonRpcResponse::success(id, serde_json::json!({})).into())
        }

        // Stateful handshake (2025-11-25 and earlier).
        methods::request::INITIALIZE => {
            Box::pin(async {
                // Bound stale-session growth: reclaim idle sessions (and their
                // routes) whenever a new one is minted.
                shared.sweep_idle_sessions().await;
                let reply =
                    handle_initialize(&server, router, supported, shared, &req, ext, &cancel)
                        .await?;
                // A successfully initialized session gets a delivery route, so
                // list_changed notifications can reach it from the start.
                if matches!(&reply, JsonRpcMessage::Response(r) if r.error.is_none())
                    && let Some(sid) = session_id(ext)
                {
                    subs.legacy_touch(sid, ext);
                }
                Ok(reply)
            })
            .await
        }

        // Version-gated methods (every capability `*/list|read|get|call|complete`).
        methods::request::TOOLS_LIST
        | methods::request::TOOLS_CALL
        | methods::request::RESOURCES_LIST
        | methods::request::RESOURCES_TEMPLATES_LIST
        | methods::request::RESOURCES_READ
        | methods::request::PROMPTS_LIST
        | methods::request::PROMPTS_GET
        | methods::request::COMPLETION_COMPLETE => {
            match route {
                VersionRoute::Modern => {
                    let mut ctx = build_context(&req, ext);
                    ctx.cancellation = cancel;
                    // Draft logging opt-in: an unrecognized level rejects the
                    // request (logging spec §Error Handling).
                    match extract_log_level(req.params.as_ref()) {
                        Ok(level) => ctx.log_level = level,
                        Err(e) => return Ok(error_response(id, &e)),
                    }
                    // Draft Tasks extension (SEP-2663): a `tools/call` from a
                    // client that declared a call-augmenting extension may be
                    // converted into a task (`CreateTaskResult`) instead of
                    // running synchronously. The extension decides per call; a
                    // `None` here falls through to the normal dispatch.
                    if !shared.extensions.is_empty()
                        && method == methods::request::TOOLS_CALL
                        && let Some(resp) = Box::pin(async {
                            match try_augment_call(
                                &server,
                                router,
                                &req,
                                &ctx,
                                shared,
                                &shared.extensions,
                                &id,
                            )
                            .await
                            {
                                augment::AugmentOutcome::Handled(resp) => Some(resp),
                                augment::AugmentOutcome::PassThrough(Some((params, tool))) => Some(
                                    capability::call_prepared_tool::<S, DraftWire>(
                                        server.clone(),
                                        router,
                                        &req,
                                        &ctx,
                                        shared,
                                        capability::PreparedToolCall {
                                            id: id.clone(),
                                            params,
                                            tool,
                                        },
                                    )
                                    .await,
                                ),
                                augment::AugmentOutcome::PassThrough(None) => None,
                            }
                        })
                        .await
                    {
                        return Ok(resp);
                    }
                    Ok(
                        dispatch_capability::<S, DraftWire>(server, router, &req, &ctx, shared, id)
                            .await,
                    )
                }
                VersionRoute::Legacy(revision) => {
                    Box::pin(async {
                        let mut ctx = match legacy_context(shared, &req, ext).await? {
                            Ok(ctx) => ctx,
                            Err(response) => return Ok(response),
                        };
                        ctx.cancellation = cancel;
                        // Keep the session's stdio delivery route fresh for
                        // server-initiated notifications.
                        if let Some(sid) = session_id(ext) {
                            subs.legacy_touch(sid, ext);
                        }
                        // Core Tasks (2025-11-25 only): an augmented tools/call
                        // detaches into a task. (`tools/list` advertises
                        // `taskSupport` on the shared path.) `2025-06-18` predates
                        // Tasks, so a `task` field on a call from that revision is
                        // an unknown param it ignores.
                        if let Some(store) = tasks.as_ref().filter(|_| revision.has_tasks())
                            && method == methods::request::TOOLS_CALL
                        {
                            // Resolved (and visibility-checked) once, so a hidden
                            // tool is refused as unknown before its task support
                            // could say anything about it.
                            let (params, tool) = match capability::prepare_tool::<S, LegacyWire>(
                                &server,
                                router,
                                &req,
                                &ctx,
                                shared,
                                id.clone(),
                            )
                            .await
                            {
                                Ok(prepared) => prepared,
                                Err(response) => return Ok(*response),
                            };
                            let support = legacy_tasks::effective_task_support(
                                &tool,
                                shared.undeclared_tasks,
                            );
                            let as_task = has_task_field(req.params.as_ref());
                            // tasks.mdx §Tool-Level Negotiation: a `forbidden` tool
                            // invoked as a task SHOULD get `-32601`, and a
                            // `required` one invoked without MUST.
                            let refused = match support {
                                TaskSupport::Forbidden => as_task,
                                TaskSupport::Required => !as_task,
                                TaskSupport::Optional => false,
                            };
                            if refused {
                                let why = if as_task {
                                    format!("tool `{}` cannot run as a task", tool.name)
                                } else {
                                    format!("tool `{}` must be invoked as a task", tool.name)
                                };
                                return Ok(error_response_for(
                                    id,
                                    &revision.version(),
                                    &McpError::method_not_found(why),
                                ));
                            }
                            if as_task {
                                return Ok(task_augmented_call(
                                    server,
                                    router,
                                    (store, &shared.task_input),
                                    &req,
                                    legacy_tasks::LegacyTaskCall {
                                        ctx,
                                        id,
                                        params,
                                        validators: shared.validators.clone(),
                                        output_schema: tool.output_schema.clone(),
                                        grace: shared.handler_grace(),
                                    },
                                )
                                .await);
                            }
                            return Ok(capability::call_prepared_tool::<S, LegacyWire>(
                                server,
                                router,
                                &req,
                                &ctx,
                                shared,
                                capability::PreparedToolCall { id, params, tool },
                            )
                            .await);
                        }
                        Ok(match revision {
                            LegacyRevision::V2025_11_25 => {
                                dispatch_capability::<S, LegacyWire>(
                                    server, router, &req, &ctx, shared, id,
                                )
                                .await
                            }
                            LegacyRevision::V2025_06_18 => {
                                dispatch_capability::<S, Legacy0618Wire>(
                                    server, router, &req, &ctx, shared, id,
                                )
                                .await
                            }
                        })
                    })
                    .await
                }
                VersionRoute::Unsupported(requested) => {
                    Ok(unsupported_version(id, requested, supported))
                }
                VersionRoute::InvalidEnvelope(field) => Ok(invalid_envelope(id, field, supported)),
            }
        }

        // Legacy resource subscriptions (2025-11-25; the draft subscribes via
        // `subscriptions/listen` instead).
        methods::request::RESOURCES_SUBSCRIBE | methods::request::RESOURCES_UNSUBSCRIBE => {
            Box::pin(async {
                match route {
                    VersionRoute::Legacy(revision) => {
                        let version = revision.version();
                        let ctx = match legacy_context(shared, &req, ext).await? {
                            Ok(ctx) => ctx,
                            Err(response) => return Ok(response),
                        };
                        // Served exactly when `resources.subscribe` is advertised.
                        if !router.capability_flags(&server).resources_subscribe {
                            return Ok(error_response_for(
                                id,
                                &version,
                                &McpError::method_not_found(method),
                            ));
                        }
                        let uri = match parse_uri_param(req.params.as_ref(), method) {
                            Ok(uri) => uri,
                            Err(e) => return Ok(error_response_for(id, &version, &e)),
                        };
                        // `legacy_context` proved the session id is present.
                        let sid = session_id(ext).unwrap_or_default();
                        if method == methods::request::RESOURCES_SUBSCRIBE {
                            // A hidden resource is unreachable, and that has to
                            // include watching it: every `resources/updated` names
                            // its URI, so a subscription the policy would refuse a
                            // read of is the same disclosure on a timer. It must
                            // also be *answered* as a URI the server does not have
                            // is — subscribe never checks existence, so that is a
                            // plain success — or the refusal itself enumerates
                            // what is hidden. So it succeeds and records nothing.
                            match resource_hidden(shared, router, &server, &ctx, &uri).await {
                                Ok(true) => {}
                                Ok(false) => {
                                    if let Err(e) = subs.legacy_subscribe(sid, ext, uri, &ctx) {
                                        return Ok(error_response_for(id, &version, &e));
                                    }
                                }
                                Err(e) => return Ok(error_response_for(id, &version, &e)),
                            }
                        } else {
                            subs.legacy_unsubscribe(sid, &uri);
                        }
                        Ok(JsonRpcResponse::success(id, serde_json::json!({})).into())
                    }
                    VersionRoute::Modern => {
                        Ok(error_response(id, &McpError::method_not_found(method)))
                    }
                    VersionRoute::Unsupported(requested) => {
                        Ok(unsupported_version(id, requested, supported))
                    }
                    VersionRoute::InvalidEnvelope(field) => {
                        Ok(invalid_envelope(id, field, supported))
                    }
                }
            })
            .await
        }

        // Legacy per-session log-level opt-in (2025-11-25; the draft replaced
        // the RPC with the per-request `_meta` `logLevel` key).
        methods::request::LOGGING_SET_LEVEL => {
            Box::pin(async {
                match route {
                    VersionRoute::Legacy(_) => {
                        if let Err(response) = legacy_context(shared, &req, ext).await? {
                            return Ok(response);
                        }
                        if !router.has_logging() {
                            return Ok(error_response(id, &McpError::method_not_found(method)));
                        }
                        let level = match parse_set_level_params(req.params.as_ref()) {
                            Ok(level) => level,
                            Err(e) => return Ok(error_response(id, &e)),
                        };
                        // `legacy_context` proved the session id is present.
                        if let Some(sid) = ext.get::<SessionId>() {
                            let updated = sessions
                                .update(sid, &|state| state.log_level = Some(level))
                                .await?;
                            if !updated {
                                return Err(ProtocolError::UnknownSession(sid.as_str().to_owned()));
                            }
                        }
                        Ok(JsonRpcResponse::success(id, serde_json::json!({})).into())
                    }
                    VersionRoute::Modern => {
                        Ok(error_response(id, &McpError::method_not_found(method)))
                    }
                    VersionRoute::Unsupported(requested) => {
                        Ok(unsupported_version(id, requested, supported))
                    }
                    VersionRoute::InvalidEnvelope(field) => {
                        Ok(invalid_envelope(id, field, supported))
                    }
                }
            })
            .await
        }

        // Core Tasks methods (2025-11-25; `2026-07-28` serves Tasks as an
        // extension instead).
        methods::request::TASKS_LIST
        | methods::request::TASKS_GET
        | methods::request::TASKS_CANCEL
        | methods::request::TASKS_RESULT => {
            Box::pin(async {
                match route {
                    // `2025-06-18` predates Tasks entirely, so its clients get the
                    // same `-32601` the draft's do (the draft serves Tasks as an
                    // extension instead).
                    VersionRoute::Legacy(rev) if !rev.has_tasks() => {
                        Ok(error_response(id, &McpError::method_not_found(method)))
                    }
                    VersionRoute::Legacy(_) => {
                        // Same session gate as every other legacy method.
                        if let Err(response) = legacy_context(shared, &req, ext).await? {
                            return Ok(response);
                        }
                        // Served exactly when advertised: `initialize` offers the
                        // `tasks` capability only to a server that has tools.
                        let Some(store) = tasks.as_ref().filter(|_| router.has_tools()) else {
                            return Ok(error_response_for(
                                id,
                                &ProtocolVersion::V2025_11_25,
                                &McpError::method_not_found(method),
                            ));
                        };
                        // `legacy_context` proved the session id is present.
                        let sid = session_id(ext).unwrap_or_default().to_owned();
                        Ok(handle_tasks_method(
                            (store, &shared.task_input),
                            &sid,
                            method,
                            &req,
                            ext,
                            id,
                        )
                        .await)
                    }
                    VersionRoute::Modern => {
                        Ok(error_response(id, &McpError::method_not_found(method)))
                    }
                    VersionRoute::Unsupported(requested) => {
                        Ok(unsupported_version(id, requested, supported))
                    }
                    VersionRoute::InvalidEnvelope(field) => {
                        Ok(invalid_envelope(id, field, supported))
                    }
                }
            })
            .await
        }

        other => Ok(error_response(id, &McpError::method_not_found(other))),
    }
}

// ---- version routing ---------------------------------------------------------

enum VersionRoute {
    Modern,
    Legacy(LegacyRevision),
    /// Requested version is named but not supported.
    Unsupported(Option<String>),
    /// SEP-2575: the `2026-07-28` request envelope is missing a required
    /// `_meta` field (the name is carried so the error says which). Distinct
    /// from [`Unsupported`](Self::Unsupported) because the request is
    /// malformed rather than asking for a revision we decline to speak — the
    /// schema marks both fields required, so their absence is invalid params.
    InvalidEnvelope(&'static str),
}

/// Which stateful revision a legacy-routed request speaks.
///
/// Both share the whole dispatch path — the `initialize` handshake, the
/// session gate, inline bidirectional client interaction — and differ only in
/// the wire types their results widen to, plus the methods `2025-11-25` added.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LegacyRevision {
    V2025_06_18,
    V2025_11_25,
}

impl LegacyRevision {
    /// The wire version this revision names.
    const fn version(self) -> ProtocolVersion {
        match self {
            Self::V2025_06_18 => ProtocolVersion::V2025_06_18,
            Self::V2025_11_25 => ProtocolVersion::V2025_11_25,
        }
    }

    /// Whether this revision has core Tasks (`tasks/*`, `Tool.execution`).
    /// `2025-06-18` predates them entirely.
    fn has_tasks(self) -> bool {
        self.version().has_core_tasks()
    }
}

fn classify_version(params: Option<&Value>, supported: &[ProtocolVersion]) -> VersionRoute {
    match version::request_protocol_version(params) {
        Some(v) if !supported.contains(&v) => {
            VersionRoute::Unsupported(Some(v.as_str().to_owned()))
        }
        Some(ProtocolVersion::V2025_06_18) => VersionRoute::Legacy(LegacyRevision::V2025_06_18),
        Some(ProtocolVersion::V2025_11_25) => VersionRoute::Legacy(LegacyRevision::V2025_11_25),
        // The stateless wire also requires `clientCapabilities` — it is what
        // gates which input requests the server may send back (SEP-2322), so
        // proceeding without it would mean guessing.
        Some(_) => match meta::missing_request_envelope_field(params) {
            Some(field) => VersionRoute::InvalidEnvelope(field),
            None => VersionRoute::Modern,
        },
        // No version at all. A legacy session's requests are stamped by the
        // transport before they reach here, so this is a stateless client that
        // omitted a required field, not an un-negotiated legacy one.
        None => VersionRoute::InvalidEnvelope(meta::keys::PROTOCOL_VERSION),
    }
}

/// Read the value a [`HeaderParam`] mirrors out of a call's `arguments`.
fn argument_at<'a>(
    arguments: &'a serde_json::Map<String, Value>,
    path: &[String],
) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(arguments.get(first)?, |v, key| v.get(key))
}

/// SEP-2575 `-32602` for a malformed `2026-07-28` request envelope, naming the
/// missing field and — since a client that omitted the version usually needs
/// it — the versions this build serves.
fn invalid_envelope(id: RequestId, field: &str, supported: &[ProtocolVersion]) -> JsonRpcMessage {
    let err = JsonRpcError {
        // JSON-RPC's own Invalid Params, not an MCP-allocated code.
        code: turbomcp_core::codes::INVALID_PARAMS,
        message: format!("request `_meta` is missing the required field `{field}`"),
        data: Some(serde_json::json!({
            "missingField": field,
            "supported": supported.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
        })),
    };
    JsonRpcResponse::error(id, err).into()
}

/// Methods that earlier revisions define but `2026-07-28` removed. On the
/// stateless wire they are simply unknown — the transports spec has the server
/// answer `-32601` (and HTTP 404), not silently serve them, so a client cannot
/// mistake a tolerated legacy call for a supported one.
///
/// `initialize` and `ping` are here rather than handled with the rest because
/// they are answered before version routing: `initialize` opens a session and
/// `ping` is pure liveness, so neither goes through `classify_version`.
const REMOVED_IN_STATELESS: &[&str] = &[
    methods::request::INITIALIZE,
    methods::request::PING,
    methods::request::LOGGING_SET_LEVEL,
    methods::request::RESOURCES_SUBSCRIBE,
    methods::request::RESOURCES_UNSUBSCRIBE,
];

// ---- transport-asserted identifiers --------------------------------------------

/// The session the transport (or session adapter) attached to the request.
fn session_id(ext: &Extensions) -> Option<&str> {
    ext.get::<SessionId>().map(SessionId::as_str)
}

/// The connection the transport attached to the request.
fn connection_id(ext: &Extensions) -> Option<&str> {
    ext.get::<ConnectionId>().map(ConnectionId::as_str)
}

/// The scope a `notifications/cancelled` may reach: the session when there is
/// one, the connection otherwise.
///
/// Connection alone was too narrow for Streamable HTTP, where the connection id
/// is minted **per POST**: a client's cancellation arrives on a different POST
/// than the request it names, so it matched nothing and the server kept working
/// on an answer no one would read. `2025-11-25` is explicit that a disconnect
/// is *not* a cancellation there, so the notification is the only signal, and
/// the session is the scope it is sent in.
///
/// Where there is no session — stdio, WebSocket, the stateless wire — this is
/// the connection id exactly as before, so the "same connection" guarantee is
/// unchanged for every transport that had it.
fn cancel_scope(ext: &Extensions) -> Option<&str> {
    session_id(ext).or_else(|| connection_id(ext))
}

/// Serialize a wire result into a success response, mapping the (practically
/// impossible) serialization failure to an internal error rather than panicking.
fn ok_value<T: Serialize>(id: RequestId, value: &T) -> JsonRpcMessage {
    match serde_json::to_value(value) {
        Ok(v) => JsonRpcResponse::success(id, v).into(),
        Err(e) => error_response(id, &McpError::internal(format!("serialize result: {e}"))),
    }
}

/// Run `call` to its end, or until `grace` after `cancel` fires, whichever
/// comes first (with no grace, to its end): what a
/// [cooperatively](Cancellation::Cooperative) cancelled handler is given to
/// stop on its own. `None`: it was stopped.
async fn within_grace<F: Future>(
    call: F,
    cancel: CancellationToken,
    grace: Option<std::time::Duration>,
) -> Option<F::Output> {
    let Some(grace) = grace else {
        return Some(call.await);
    };
    tokio::select! {
        biased;
        out = call => Some(out),
        () = async {
            cancel.cancelled().await;
            tokio::time::sleep(grace).await;
        } => None,
    }
}

/// What a panic said, for the log.
fn panic_detail(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a non-string panic payload")
}

/// The answer a handler that was stopped leaves: its token has fired, so the
/// dispatcher never sends it.
fn stopped<E>(id: RequestId) -> Result<JsonRpcMessage, E> {
    Ok(error_response(
        id,
        &McpError::internal("the handler was stopped"),
    ))
}

/// Render an error whose code is the same on every revision (`-32601`,
/// `-32602`, `-32603`, …), for the paths that answer before the request's
/// version is known: an unknown method, a malformed envelope. An error that
/// might carry a version-split code — anything a handler returned — goes
/// through [`error_response_for`] with the revision the request speaks; the
/// debug assertion catches a mix-up in tests.
fn error_response(id: RequestId, err: &McpError) -> JsonRpcMessage {
    debug_assert_eq!(
        err.jsonrpc_code(&ProtocolVersion::V2025_06_18),
        err.jsonrpc_code(&ProtocolVersion::V2026_07_28),
        "error_response on a version-split error; use error_response_for: {err}"
    );
    error_response_for(id, &ProtocolVersion::LATEST, err)
}

/// Render `err` as `version` spells it (see `McpError::jsonrpc_code` for the
/// codes that differ by revision).
fn error_response_for(id: RequestId, version: &ProtocolVersion, err: &McpError) -> JsonRpcMessage {
    JsonRpcResponse::error(id, err.to_jsonrpc_error_verbose(version)).into()
}

/// The answer for a task-required tool no extension made a task of. "If a
/// server is unable to service a request to a client that does not declare
/// this extension capability without returning `CreateTaskResult`, the server
/// MUST return an error with the code `-32021`", naming the extension to
/// declare. A client that did declare one was refused a task for another
/// reason (the registry is full), which is the server's to report.
fn task_required_refusal(
    shared: &Shared,
    ctx: &RequestContext,
    id: RequestId,
    tool: &str,
) -> JsonRpcMessage {
    let undeclared = shared
        .extensions
        .iter()
        .filter(|e| e.augments_calls())
        .find(|e| !ctx.supports_extension(e.id()));
    match undeclared {
        Some(extension) => missing_capability_response(id, &ctx.protocol_version, extension.id()),
        None => error_response(
            id,
            &McpError::internal(format!(
                "the tool `{tool}` runs only as a task, and no task could be created for it"
            )),
        ),
    }
}

/// Missing Required Client Capability (SEP-2663): the client requested an
/// extension's behavior without declaring its capability. The `data` names the
/// required extension so the client can re-declare and retry. `-32021` exists
/// only on the stateless wire; the stateful revisions spell it Invalid Params,
/// as [`McpErrorKind::MissingRequiredCapability`](turbomcp_core::McpErrorKind::MissingRequiredCapability) does.
fn missing_capability_response(
    id: RequestId,
    version: &ProtocolVersion,
    extension_id: &str,
) -> JsonRpcMessage {
    let code = if version.is_stateless() {
        turbomcp_core::codes::MISSING_REQUIRED_CLIENT_CAPABILITY
    } else {
        turbomcp_core::codes::INVALID_PARAMS
    };
    let err = JsonRpcError {
        code,
        message: "missing required client capability".to_owned(),
        data: Some(serde_json::json!({
            "requiredCapabilities": { "extensions": { extension_id: {} } }
        })),
    };
    JsonRpcResponse::error(id, err).into()
}

enum PendingOutcome {
    Answered(Result<JsonRpcMessage, ProtocolError>),
    Early(Result<Option<JsonRpcMessage>, ProtocolError>),
}

#[cold]
fn await_abort_pending<'a>(
    mut call: futures::future::BoxFuture<'a, Result<JsonRpcMessage, ProtocolError>>,
    cancel: &'a CancellationToken,
    clock: Option<&'a crate::clock::CallClock>,
    abandoned_handshake: Option<(SessionId, Shared)>,
    guard: &'a Option<crate::inflight::InFlightGuard>,
    session_for_cancel: Option<&'a SessionId>,
    id: RequestId,
) -> futures::future::BoxFuture<'a, PendingOutcome> {
    Box::pin(async move {
        let limit = async {
            match clock {
                Some(clock) => {
                    clock.run_out().await;
                    cancel.is_cancelled()
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if let Some((session, shared_for_handshake)) = abandoned_handshake {
                    handshake::abandon(&shared_for_handshake, &session).await;
                }
                PendingOutcome::Early(cancellation_outcome(guard, session_for_cancel))
            }
            out = &mut call => PendingOutcome::Answered(out),
            cancelled = limit => {
                cancel.cancel();
                if let Some((session, shared_for_handshake)) = abandoned_handshake {
                    handshake::abandon(&shared_for_handshake, &session).await;
                }
                if cancelled {
                    PendingOutcome::Early(cancellation_outcome(guard, session_for_cancel))
                } else {
                    PendingOutcome::Early(Ok(Some(error_response(
                        id,
                        &McpError::timeout("the call exceeded the server's time limit"),
                    ))))
                }
            }
        }
    })
}

#[cold]
#[allow(clippy::too_many_arguments)]
fn await_cooperative_pending<'a>(
    call: futures::future::BoxFuture<'static, Result<JsonRpcMessage, ProtocolError>>,
    cancel: &'a CancellationToken,
    clock: Option<&'a crate::clock::CallClock>,
    grace: Option<std::time::Duration>,
    admission: Option<turbomcp_service::spi::Admission>,
    abandoned_handshake: Option<(SessionId, Shared)>,
    guard: &'a Option<crate::inflight::InFlightGuard>,
    session_for_cancel: Option<&'a SessionId>,
    id: RequestId,
) -> futures::future::BoxFuture<'a, PendingOutcome> {
    Box::pin(async move {
        let held = admission.as_ref().and_then(|slot| slot.take());
        let abandoned = cancel.clone().drop_guard();
        let cancelled_in_task = cancel.clone();
        let grace_cancel = cancel.clone();
        let span = tracing::Span::current();
        let spawned =
            tokio::spawn(tracing::Instrument::instrument(
                async move {
                    let _held = held;
                    match futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                        within_grace(call, grace_cancel, grace),
                    ))
                    .await
                    {
                        Ok(res) => res,
                        Err(panic) if cancelled_in_task.is_cancelled() => {
                            tracing::error!(
                                panic = panic_detail(&*panic),
                                "a handler panicked after its request was cancelled"
                            );
                            None
                        }
                        Err(panic) => std::panic::resume_unwind(panic),
                    }
                },
                span,
            ));
        let id_for_stopped = id.clone();
        let cancelled_for_join = cancel.clone();
        let dispatch = async move {
            let out = spawned.await;
            abandoned.disarm();
            match out {
                Ok(Some(out)) => out,
                // Stopped at the end of its grace: its token has
                // fired, so this answer is never sent.
                Ok(None) => stopped(id_for_stopped),
                // A panicking handler reaches our panic guard as it
                // does unspawned, unless its request was cancelled:
                // that one is owed no answer, `-32603` included.
                Err(e) => match e.try_into_panic() {
                    Ok(panic) if !cancelled_for_join.is_cancelled() => {
                        std::panic::resume_unwind(panic)
                    }
                    Ok(panic) => {
                        tracing::error!(
                            panic = panic_detail(&*panic),
                            "a handler panicked after its request was cancelled"
                        );
                        stopped(id_for_stopped)
                    }
                    Err(_) => stopped(id_for_stopped),
                },
            }
        };
        let limit = async {
            match clock {
                Some(clock) => {
                    clock.run_out().await;
                    cancel.is_cancelled()
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            // Under `Cancellation::Cooperative`, the spawned
            // `within_grace` task detaches and finishes within
            // `cancellation_grace`, while `handle()` returns
            // immediately so the SSE stream, `RequestLifetime`,
            // and `InFlightGuard` release without stalling.
            () = cancel.cancelled() => {
                if let Some((session, shared_for_handshake)) = abandoned_handshake {
                    handshake::abandon(&shared_for_handshake, &session).await;
                }
                PendingOutcome::Early(cancellation_outcome(guard, session_for_cancel))
            }
            out = dispatch => PendingOutcome::Answered(out),
            cancelled = limit => {
                // The handler is dropped here; firing the token
                // tells anything it spawned to stop too.
                cancel.cancel();
                if let Some((session, shared_for_handshake)) = abandoned_handshake {
                    handshake::abandon(&shared_for_handshake, &session).await;
                }
                // A request cancelled before its limit is owed
                // nothing, the timeout error included.
                if cancelled {
                    PendingOutcome::Early(cancellation_outcome(guard, session_for_cancel))
                } else {
                    PendingOutcome::Early(Ok(Some(error_response(
                        id,
                        &McpError::timeout("the call exceeded the server's time limit"),
                    ))))
                }
            }
        }
    })
}

pub(super) fn unsupported_version(
    id: RequestId,
    requested: Option<String>,
    supported: &[ProtocolVersion],
) -> JsonRpcMessage {
    let err = McpError::unsupported_protocol_version(
        requested,
        supported.iter().map(|v| v.as_str().to_owned()).collect(),
    );
    error_response_for(id, &ProtocolVersion::LATEST, &err)
}

#[cfg(test)]
mod future_size_tests {
    use super::*;

    #[derive(Clone)]
    struct NoopServer;

    impl McpServerCore for NoopServer {
        fn server_info(&self) -> turbomcp_core::Implementation {
            turbomcp_core::Implementation::new("noop", "1.0.0")
        }
    }

    #[test]
    fn dispatch_future_sizes_stay_bounded() {
        let dispatcher = VersionDispatcher::new(NoopServer, MethodRouter::new());
        let req = JsonRpcRequest::new(
            1_i64,
            "tools/call",
            Some(serde_json::json!({
                "name": "add",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            })),
        );
        let ext = Extensions::new();
        let handle_fut = handle(
            dispatcher.server.clone(),
            Arc::clone(&dispatcher.router),
            Arc::clone(&dispatcher.supported),
            dispatcher.shared.clone(),
            JsonRpcMessage::Request(req.clone()),
            ext.clone(),
            None,
        );
        let handle_req_fut = handle_request(
            dispatcher.server.clone(),
            &dispatcher.router,
            &dispatcher.supported,
            &dispatcher.shared,
            req,
            &ext,
            CancellationToken::new(),
            VersionRoute::Modern,
        );
        let handle_bytes = std::mem::size_of_val(&handle_fut);
        let handle_req_bytes = std::mem::size_of_val(&handle_req_fut);
        println!("handle future size: {handle_bytes} bytes");
        println!("handle_request future size: {handle_req_bytes} bytes");
        assert!(
            handle_bytes <= 2048,
            "handle future too large: {handle_bytes} bytes"
        );
        assert!(
            handle_req_bytes <= 4096,
            "handle_request future too large: {handle_req_bytes} bytes"
        );
    }
}
