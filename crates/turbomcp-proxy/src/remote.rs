//! [`RemoteServer`]: an upstream MCP server, served as if it were local.

use std::future::Future;
use std::sync::Arc;

use parking_lot::Mutex;
use std::time::Duration;

use tokio::sync::broadcast;
use turbomcp_client::{CallOptions, ClientBuilder, ConnectMode};
use turbomcp_core::{
    Implementation, McpError, McpErrorKind, McpResult, ProtocolVersion, RequestContext,
};
use turbomcp_protocol::neutral;
use turbomcp_server::bus::Change;
use turbomcp_server::{
    CallToolContext, CompleteContext, GetPromptContext, ListPromptsContext,
    ListResourceTemplatesContext, ListResourcesContext, ListToolsContext, McpServerCore,
    MethodRouter, ReadResourceContext, ServerBuilder, ServerNotifier, Subscriber, UriTemplate,
    WatchContext, WithCompletions, WithPrompts, WithResources, WithTools,
};
use turbomcp_service::{EndedSession, SessionObserver, Transport};

use crate::bridge::Bridge;
use crate::link::{Dial, Lease, Link, Linker};
use crate::pool::{DEFAULT_IDLE, DEFAULT_MAX, DEFAULT_MAX_PER_CALLER, Pool, UpstreamKey};
use crate::{OutboundAuth, ProxyError, Upstream};

/// How long a looked-up catalogue is trusted before it is fetched again,
/// unless the upstream says it changed first.
const DEFAULT_CATALOG_TTL: Duration = Duration::from_secs(30);

/// How many refused upstream templates are logged by name; later ones are
/// still refused, without a line each.
const MAX_REFUSALS_LOGGED: usize = 64;

/// The ceiling on one forwarded call, however much progress it reports.
const DEFAULT_MAX_CALL: Duration = Duration::from_secs(60 * 60);

/// How many changes a slow [`RemoteServer::changes`] receiver may fall
/// behind before it skips the oldest.
const CHANGE_BUFFER: usize = 64;

/// The pool key of the one connection [`UpstreamKey::Global`] keeps.
pub(crate) const GLOBAL_KEY: &str = "global";

/// An upstream MCP server, served as if it were local.
///
/// It implements the same capability traits a `#[server]` does, by
/// forwarding each call through a [`Client`](turbomcp_client::Client)
/// connected upstream, so it is the same kind of object as a local server:
/// serve it on its own (a protocol bridge, stdio to HTTP, `2025-11-25` to
/// `2026-07-28`), or mount it in a [`Composite`](turbomcp_server::Composite)
/// beside local tools and other remotes, under the composite's
/// authentication and visibility.
///
/// What it advertises is what the upstream advertised in its handshake: a
/// remote without prompts registers no prompts, so capabilities still can't
/// drift from what is actually there.
///
/// The caller's identity and token never travel upstream (no token
/// passthrough): the proxy authenticates as itself ([`OutboundAuth`]).
/// Cancellation, progress, trace context and the upstream's requests for
/// input do travel. Which upstream connection serves a call is its
/// [`UpstreamKey`]; a connection that dies is replaced on the next call.
///
/// Cheap to clone; clones share the upstream connections.
#[derive(Clone)]
pub struct RemoteServer {
    inner: Arc<Shared>,
}

struct Shared {
    label: String,
    info: Implementation,
    instructions: Option<String>,
    capabilities: neutral::ServerCapabilities,
    version: ProtocolVersion,
    changes: broadcast::Sender<Change>,
    /// The `resources/updated` a connection kept for some callers heard:
    /// the URI, for the subscribers of that connection's pool key only.
    keyed_updates: broadcast::Sender<(String, String)>,
    /// Which of the upstream's requests for input reach downstream callers.
    inputs: crate::link::Inputs,
    /// Name the upstream in the elicitations it forwards.
    attribute_questions: bool,
    /// Pass the caller's W3C `baggage` on to the upstream.
    forward_baggage: bool,
    /// Keep the upstream tools' declared scopes, for the gateway to enforce.
    enforce_scopes: bool,
    /// Upstream connections act for their callers (token exchange), so the
    /// upstream's view of a token is the caller's, not the gateway's.
    #[cfg_attr(not(feature = "oauth"), allow(dead_code))]
    for_callers: bool,
    /// Tags the gateway gives every component of this remote.
    tags: Vec<String>,
    /// Keep the upstream's own tags.
    trust_tags: bool,
    /// The ceiling on one forwarded call.
    max_call: Duration,
    key: UpstreamKey,
    /// The resource URIs downstream clients watch (shared with the linker,
    /// so a connection opened later subscribes to them too).
    watched: crate::link::Watched,
    pool: Pool,
    /// Cancelled by [`RemoteServer::shutdown`] to terminate background change
    /// forwarding and resource-update relay tasks cleanly.
    shutdown: turbomcp_core::CancellationToken,
    /// Hashes of the upstream templates already refused and logged, up to
    /// [`MAX_REFUSALS_LOGGED`].
    refused_templates: Mutex<std::collections::HashSet<u64>>,
    /// Hashes of proxied tool names already warned about for SEP-986
    /// violations, up to [`MAX_REFUSALS_LOGGED`].
    warned_tool_names: Mutex<std::collections::HashSet<u64>>,
}

impl core::fmt::Debug for RemoteServer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RemoteServer")
            .field("upstream", &self.inner.label)
            .field("server", &self.inner.info.name)
            .field("protocol_version", &self.inner.version)
            .field("key", &self.inner.key)
            .finish_non_exhaustive()
    }
}

/// How a builder reaches its upstream.
enum Target {
    Upstream(Upstream),
    Dial { label: String, dial: Dial },
}

/// Configures and connects a [`RemoteServer`]; from [`RemoteServer::builder`]
/// or [`RemoteServer::dial`].
#[must_use = "a builder does nothing until connected"]
pub struct RemoteServerBuilder {
    target: Target,
    auth: OutboundAuth,
    client: ClientBuilder,
    catalog_ttl: Duration,
    shutdown_grace: Duration,
    forward_input: bool,
    forward_sampling: bool,
    forward_roots: bool,
    attribute_questions: bool,
    forward_baggage: bool,
    enforce_scopes: Option<bool>,
    tags: Vec<String>,
    trust_tags: bool,
    key: Option<UpstreamKey>,
    serialize: bool,
    idle: Duration,
    max: u64,
    max_per_caller: u64,
    max_call: Duration,
    #[cfg(feature = "http-client")]
    network: Option<turbomcp_auth::NetworkPolicy>,
}

impl core::fmt::Debug for RemoteServerBuilder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let target = match &self.target {
            Target::Upstream(upstream) => format!("{upstream:?}"),
            Target::Dial { label, .. } => format!("Dial({label})"),
        };
        f.debug_struct("RemoteServerBuilder")
            .field("target", &target)
            .field("auth", &self.auth)
            .field("key", &self.key)
            .field("forward_input", &self.forward_input)
            .field("serialize", &self.serialize)
            .finish_non_exhaustive()
    }
}

impl RemoteServerBuilder {
    fn new(target: Target) -> Self {
        Self {
            target,
            auth: OutboundAuth::None,
            // One malformed item upstream costs that item, not the catalogue,
            // and one malformed block of a tool result costs that block.
            client: ClientBuilder::new("turbomcp-proxy", env!("CARGO_PKG_VERSION"))
                .with_lenient_lists(true)
                .with_lenient_tool_results(true),
            catalog_ttl: DEFAULT_CATALOG_TTL,
            shutdown_grace: Duration::from_secs(2),
            forward_input: true,
            forward_sampling: false,
            forward_roots: false,
            attribute_questions: true,
            forward_baggage: false,
            enforce_scopes: None,
            tags: Vec::new(),
            trust_tags: false,
            key: None,
            serialize: false,
            idle: DEFAULT_IDLE,
            max: DEFAULT_MAX,
            max_per_caller: DEFAULT_MAX_PER_CALLER,
            max_call: DEFAULT_MAX_CALL,
            #[cfg(feature = "http-client")]
            network: None,
        }
    }

    /// Override the client name advertised to the upstream server during
    /// `initialize` (default `"turbomcp-proxy"`).
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.client = self
            .client
            .with_client_info(Implementation::new(name, env!("CARGO_PKG_VERSION")));
        self
    }

    /// Hold an HTTP or WebSocket upstream to `policy`: its scheme, and every
    /// address its name resolves to, checked at each connect (so a name
    /// rebound to an internal address is refused). Unset, the operator's
    /// URL is trusted as configured. Set
    /// [`NetworkPolicy::public_only`](turbomcp_auth::NetworkPolicy::public_only)
    /// when upstream URLs come from someone else.
    #[cfg(feature = "http-client")]
    #[cfg_attr(docsrs, doc(cfg(feature = "http-client")))]
    pub fn with_network_policy(mut self, policy: turbomcp_auth::NetworkPolicy) -> Self {
        self.network = Some(policy);
        self
    }

    /// Authenticate upstream with `auth`.
    pub fn with_auth(mut self, auth: OutboundAuth) -> Self {
        self.auth = auth;
        self
    }

    /// Negotiate the upstream revision with `mode` (default
    /// [`ConnectMode::Auto`]: `2026-07-28` where the upstream serves it).
    pub fn with_connect_mode(mut self, mode: ConnectMode) -> Self {
        self.client = self.client.with_connect_mode(mode);
        self
    }

    /// Fail an upstream request that goes `timeout` without an answer
    /// (default: the client's, 60 s). A forwarded call's clock restarts with
    /// every progress report the upstream sends, so a long operation that
    /// keeps reporting isn't cut off; [`with_max_call_duration`](Self::with_max_call_duration)
    /// is the ceiling either way.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.client = self.client.with_timeout(timeout);
        self
    }

    /// Give up on a forwarded call after `max`, whatever progress it reports
    /// (default one hour). The caller cancelling ends it sooner, as always.
    pub fn with_max_call_duration(mut self, max: Duration) -> Self {
        self.max_call = max;
        self
    }

    /// Configure the upstream client further (its identity, observers such
    /// as `ClientTelemetry`, extensions). Every upstream connection is made
    /// from it.
    pub fn with_client(mut self, configure: impl FnOnce(ClientBuilder) -> ClientBuilder) -> Self {
        self.client = configure(self.client);
        self
    }

    /// Trust a fetched catalogue (used to resolve calls) for `ttl` before
    /// fetching it again (default 30 s). A change notification from the
    /// upstream refreshes it at once either way.
    pub fn with_catalog_ttl(mut self, ttl: Duration) -> Self {
        self.catalog_ttl = ttl;
        self
    }

    /// Whether the upstream may ask downstream callers for input (default
    /// `true`): its `elicitation/create` reaches the caller whose call
    /// caused it, on whatever revision that caller speaks, as do its
    /// `sampling/createMessage` and `roots/list` where
    /// [`with_forward_sampling`](Self::with_forward_sampling) and
    /// [`with_forward_roots`](Self::with_forward_roots) allow them. Off, the proxy
    /// declares none of those capabilities upstream, so the upstream knows
    /// not to ask.
    pub fn with_forward_input(mut self, forward: bool) -> Self {
        self.forward_input = forward;
        self
    }

    /// Whether the upstream's `sampling/createMessage` reaches the caller
    /// (default `false`). Sampling runs the caller's model, at the caller's
    /// cost, on a prompt the upstream wrote: the spec's prompt-injection
    /// and cost warning. Turn it on for an upstream you trust with that.
    pub fn with_forward_sampling(mut self, forward: bool) -> Self {
        self.forward_sampling = forward;
        self
    }

    /// Whether the upstream's `roots/list` reaches the caller (default
    /// `false`): the caller's roots name its files and folders, which a
    /// third-party upstream has no claim to.
    pub fn with_forward_roots(mut self, forward: bool) -> Self {
        self.forward_roots = forward;
        self
    }

    /// Whether a forwarded elicitation names the upstream that asks (default
    /// `true`): its message reaches the caller as `"{upstream}: {message}"`.
    /// A user sent to a URL, or asked for something, by a gateway that
    /// serves several upstreams can then tell which one is asking. Sampling
    /// requests are never changed, since their text is the model's prompt.
    pub fn with_question_attribution(mut self, attribute: bool) -> Self {
        self.attribute_questions = attribute;
        self
    }

    /// Whether a call's W3C `baggage` reaches the upstream (default
    /// `false`). Its `traceparent` and `tracestate` always do, so the
    /// upstream's spans join the caller's trace. Baggage is key-value data
    /// the caller chose, and an upstream that reads a tenant or a user from
    /// it would be trusting the caller through the gateway: turn this on
    /// only when the upstream treats it as no more than the caller's say.
    pub fn with_baggage_forwarding(mut self, forward: bool) -> Self {
        self.forward_baggage = forward;
        self
    }

    /// Whether the gateway holds its callers to the scopes upstream tools
    /// declare (`#[tool(scopes(…))]`, carried in their `_meta`), filtering
    /// lists and refusing calls by them (default `false`, and `true` under
    /// [`OutboundAuth::TokenExchange`]). Those scopes are
    /// about the token presented upstream: the proxy's own, unless it
    /// exchanges the caller's. Turn this on when the gateway's callers and
    /// the upstream share one authorization server and scope vocabulary;
    /// off, the scopes are dropped from what the gateway serves, the
    /// upstream enforces them on the proxy's token, and the gateway's own
    /// access policy is its visibility and its own tools' scopes.
    pub fn with_upstream_scope_enforcement(mut self, enforce: bool) -> Self {
        self.enforce_scopes = Some(enforce);
        self
    }

    /// Tag every component this remote serves (`io.turbomcp/tags`), for the
    /// gateway's visibility policy to judge (`Visibility::with_hidden_tags`, a
    /// policy of your own).
    ///
    /// Tags are the gateway's to give: whatever `io.turbomcp/*` metadata the
    /// upstream sends is dropped, since a policy that showed components the
    /// upstream tagged `public` (or didn't tag `admin`) would be deciding on
    /// what the upstream wrote.
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Keep the tags the upstream gives its components (`io.turbomcp/tags`),
    /// beside the gateway's own: for an upstream you run, whose tags your
    /// policy may rely on. Off by default, for the reason
    /// [`with_tags`](Self::with_tags) gives.
    pub fn with_trusted_upstream_tags(mut self, trust: bool) -> Self {
        self.trust_tags = trust;
        self
    }

    /// Which upstream connection serves a call. The default follows the
    /// revision the upstream speaks: [`UpstreamKey::Global`] for a
    /// `2026-07-28` upstream, which ties every request for input to its
    /// call, and [`UpstreamKey::Principal`] for a `2025-*` one, one
    /// connection per caller, over any transport (a `2025-*` HTTP upstream
    /// may ask on its standalone stream, where nothing says whose call
    /// caused it).
    pub fn with_key(mut self, key: UpstreamKey) -> Self {
        self.key = Some(key);
        self
    }

    /// Run the calls that may ask for input (`tools/call`, `prompts/get`,
    /// `resources/read`) one at a time per upstream connection (default
    /// off), so a request for input always names its call, even on a
    /// `2025-*` stdio upstream shared by concurrent callers. Costs those
    /// calls their concurrency.
    pub fn with_serialized_input(mut self, serialize: bool) -> Self {
        self.serialize = serialize;
        self
    }

    /// Close an upstream connection that serves one authenticated caller,
    /// or one session, once no call has used it for `idle` (default ten
    /// minutes) and it holds no resource subscription a downstream client
    /// relies on. [`Duration::ZERO`] keeps them open until
    /// [`shutdown`](RemoteServer::shutdown).
    ///
    /// The connection every caller shares ([`UpstreamKey::Global`], or the
    /// one anonymous callers share under [`UpstreamKey::Principal`]) is
    /// never closed for idleness: closing it would make no room, and would
    /// end whatever the upstream keeps per connection (a browser session, a
    /// terminal) for every caller at once.
    pub fn with_idle_timeout(mut self, idle: Duration) -> Self {
        self.idle = idle;
        self
    }

    /// Keep at most `max` upstream connections open (default 1000). A call
    /// that would need another is refused as a retryable transport error
    /// (HTTP `503`); no live connection is closed to make room, so a caller
    /// opening sessions fast can't churn everyone else's.
    pub fn with_max_connections(mut self, max: u64) -> Self {
        self.max = max;
        self
    }

    /// Let one caller (one principal, or every anonymous caller together)
    /// hold at most `max` upstream connections (default 32): under
    /// [`UpstreamKey::Session`], a cap on the sessions, and for a stdio
    /// upstream the processes, any one caller can open.
    pub fn with_max_connections_per_caller(mut self, max: u64) -> Self {
        self.max_per_caller = max.max(1);
        self
    }

    /// How long a stdio upstream gets to exit after its stdin closes, and
    /// again after `SIGTERM`, before it is killed (default 2 s each).
    pub fn with_shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Connect and run the handshake. This first connection tells the proxy
    /// what the upstream serves, and serves the first key that needs one.
    ///
    /// # Errors
    /// The upstream failing to start, to connect, or to complete the
    /// handshake.
    pub async fn connect(self) -> Result<RemoteServer, ProxyError> {
        #[cfg(feature = "oauth")]
        let for_callers = matches!(self.auth, OutboundAuth::TokenExchange(_));
        #[cfg(not(feature = "oauth"))]
        let for_callers = false;
        if for_callers && self.key == Some(UpstreamKey::Global) {
            return Err(ProxyError::Config(
                "token exchange acts for each caller, so it can't share one connection \
                 (UpstreamKey::Global)"
                    .into(),
            ));
        }
        let (label, dial) = match self.target {
            Target::Upstream(upstream) => {
                let label = upstream.label();
                crate::connect::check_auth(&upstream, &self.auth)?;
                #[cfg(feature = "http-client")]
                let credential =
                    crate::connect::Credential::of(&upstream, &self.auth, self.network.as_ref())?;
                let options = Arc::new(crate::connect::ConnectOptions {
                    grace: self.shutdown_grace,
                    #[cfg(feature = "http-client")]
                    credential,
                    #[cfg(feature = "http-client")]
                    network: self.network,
                });
                let dial: Dial = Arc::new(move |client, subject| {
                    let (upstream, options) = (upstream.clone(), Arc::clone(&options));
                    Box::pin(async move {
                        crate::connect::upstream(&upstream, &options, client, subject.as_ref())
                            .await
                    })
                });
                (label, dial)
            }
            Target::Dial { label, dial } => (label, dial),
        };
        let (changes, _) = broadcast::channel(CHANGE_BUFFER);
        let (updates_tx, updates) = tokio::sync::mpsc::channel(crate::link::UPDATES_BUFFER);
        let watched = crate::link::Watched::default();
        let resync = Arc::new(std::sync::OnceLock::new());
        // Each connection keeps its own response cache, and a connection has
        // one identity upstream: the gateway's for every caller it serves,
        // or, under token exchange, one caller's. What it caches is what
        // that identity would be answered again, so no caller is served
        // another's view and the cache stays as `client` configured it.
        let linker = Linker {
            resync: Arc::clone(&resync),
            profile: Arc::default(),
            siblings: Arc::default(),
            updates: updates_tx,
            label: label.clone(),
            dial,
            client: self.client,
            catalog_ttl: self.catalog_ttl,
            inputs: crate::link::Inputs {
                elicitation: self.forward_input,
                sampling: self.forward_input && self.forward_sampling,
                roots: self.forward_input && self.forward_roots,
            },
            serialize: self.serialize,
            changes: changes.clone(),
        };
        let probe = linker.link(None, None).await?;
        let client = &probe.client;
        let version = client.protocol_version().clone();
        let key = self.key.unwrap_or(if for_callers {
            UpstreamKey::Principal
        } else if !version.is_stateful() {
            UpstreamKey::Global
        } else {
            UpstreamKey::Principal
        });
        // One connection serves every caller under `Global`, so the startup
        // connection is that key's from the start: what a client watches
        // before the first call reaches it.
        if key == UpstreamKey::Global {
            probe.adopt(GLOBAL_KEY);
        }
        let shared = Shared {
            keyed_updates: broadcast::channel(CHANGE_BUFFER).0,
            info: client
                .server_info()
                .cloned()
                .unwrap_or_else(|| Implementation::new(label.clone(), "unknown")),
            instructions: client.instructions().map(str::to_owned),
            capabilities: client.server_capabilities().clone(),
            version,
            changes,
            inputs: crate::link::Inputs {
                elicitation: self.forward_input,
                sampling: self.forward_input && self.forward_sampling,
                roots: self.forward_input && self.forward_roots,
            },
            attribute_questions: self.attribute_questions,
            forward_baggage: self.forward_baggage,
            enforce_scopes: self.enforce_scopes.unwrap_or(for_callers),
            for_callers,
            tags: self.tags,
            trust_tags: self.trust_tags,
            max_call: self.max_call,
            key,
            label,
            watched,
            shutdown: turbomcp_core::CancellationToken::new(),
            refused_templates: Mutex::default(),
            warned_tool_names: Mutex::default(),
            pool: {
                // The startup connection is the gateway's own: under token
                // exchange it must never serve a caller.
                let spare = if for_callers {
                    probe.shutdown().await;
                    None
                } else {
                    Some(probe)
                };
                Pool::new(
                    key,
                    linker,
                    spare,
                    (
                        (!self.idle.is_zero()).then_some(self.idle),
                        self.max,
                        self.max_per_caller,
                    ),
                    for_callers,
                )
            },
        };
        let remote = RemoteServer {
            inner: Arc::new(shared),
        };
        let weak = Arc::downgrade(&remote.inner);
        let _ = resync.set(Arc::new(move |link: Arc<Link>, opening: bool| {
            let weak = weak.clone();
            Box::pin(async move {
                if let Some(inner) = weak.upgrade() {
                    RemoteServer { inner }.resync(&link, opening).await;
                }
            }) as futures::future::BoxFuture<'static, ()>
        }) as crate::link::Resync);
        remote.relay_owned_updates(updates);
        Ok(remote)
    }
}

impl RemoteServer {
    /// Configure a connection to `upstream`.
    pub fn builder(upstream: Upstream) -> RemoteServerBuilder {
        RemoteServerBuilder::new(Target::Upstream(upstream))
    }

    /// Connect to `upstream` with the defaults.
    ///
    /// # Errors
    /// As [`RemoteServerBuilder::connect`].
    pub async fn connect(upstream: Upstream) -> Result<Self, ProxyError> {
        Self::builder(upstream).connect().await
    }

    /// Configure an upstream reached over transports of your own: `open`
    /// opens one (an in-process pair, a socket the embedding application
    /// dials) each time the proxy needs a connection.
    pub fn dial<F, Fut, T>(label: impl Into<String>, open: F) -> RemoteServerBuilder
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = std::io::Result<T>> + Send + 'static,
        T: Transport + 'static,
    {
        let label = label.into();
        let name = label.clone();
        let dial: Dial = Arc::new(move |client: ClientBuilder, _subject| {
            let opening = open();
            let upstream = name.clone();
            Box::pin(async move {
                let transport = opening.await.map_err(|source| ProxyError::Dial {
                    upstream: upstream.clone(),
                    source,
                })?;
                let client =
                    client
                        .connect(transport)
                        .await
                        .map_err(|source| ProxyError::Connect {
                            upstream,
                            source: Box::new(source),
                        })?;
                Ok((client, None))
            })
        });
        RemoteServerBuilder::new(Target::Dial { label, dial })
    }

    /// Connect over one transport of your own, as `client` configures: one
    /// connection for every caller ([`UpstreamKey::Global`]), never closed
    /// for idleness and not reopened if it closes. The upstream's requests for input are bridged to
    /// downstream callers; handlers set on `client` for them are replaced.
    /// A gateway usually wants
    /// [`with_lenient_lists`](turbomcp_client::ClientBuilder::with_lenient_lists)
    /// and
    /// [`with_lenient_tool_results`](turbomcp_client::ClientBuilder::with_lenient_tool_results)
    /// on `client`, as the builder's default client has them: one malformed
    /// item upstream then costs that item, not the whole catalogue, and one
    /// malformed block of a tool result costs that block, not the call.
    ///
    /// # Errors
    /// The handshake failing.
    pub async fn over<T: Transport + 'static>(
        label: impl Into<String>,
        client: ClientBuilder,
        transport: T,
    ) -> Result<Self, ProxyError> {
        let once = Mutex::new(Some(transport));
        Self::dial(label, move || {
            let transport = once.lock().take();
            async move {
                transport.ok_or_else(|| {
                    std::io::Error::other("the transport given to `RemoteServer::over` closed")
                })
            }
        })
        .with_client(|_| client)
        .with_key(UpstreamKey::Global)
        .connect()
        .await
    }

    /// What the upstream advertised in its handshake.
    #[must_use]
    pub fn capabilities(&self) -> &neutral::ServerCapabilities {
        &self.inner.capabilities
    }

    /// The revision the upstream speaks (the downstream speaks any).
    #[must_use]
    pub fn protocol_version(&self) -> &ProtocolVersion {
        &self.inner.version
    }

    /// Which upstream connection serves a call.
    #[must_use]
    pub fn key(&self) -> UpstreamKey {
        self.inner.key
    }

    /// The upstream's change notifications (`*/list_changed`,
    /// `resources/updated`), from every connection, for wiring to a
    /// downstream server; see [`forward_changes_to`](Self::forward_changes_to).
    ///
    /// A `resources/updated` is here only under [`UpstreamKey::Global`].
    /// Under a per-caller key it is heard on one caller's connection and is
    /// that caller's alone (and whoever shares the key), so only
    /// [`forward_changes_to`](Self::forward_changes_to) delivers it, to
    /// them.
    #[must_use]
    pub fn changes(&self) -> broadcast::Receiver<Change> {
        self.inner.changes.subscribe()
    }

    /// Announce the upstream's changes through `notifier`, the downstream
    /// server's (`Server::notifier`), so clients connected to it refresh
    /// their lists. Runs until [`shutdown`](Self::shutdown), the returned
    /// handle is aborted, or the remote goes away.
    ///
    /// Changes are gathered for a moment and each announced once: with a
    /// connection per caller, one upstream change arrives once per
    /// connection, and every downstream client would otherwise re-list that
    /// many times.
    ///
    /// A `resources/updated` heard on a connection kept for some callers
    /// (under [`UpstreamKey::Principal`] or [`UpstreamKey::Session`]) goes
    /// only to the subscribers that connection serves
    /// ([`ServerNotifier::resource_updated_to`]); under
    /// [`UpstreamKey::Global`] it goes to every subscriber of the URI.
    pub fn forward_changes_to(&self, notifier: ServerNotifier) -> tokio::task::JoinHandle<()> {
        let mut rx = self.changes();
        let mut keyed = self.inner.keyed_updates.subscribe();
        let key = self.inner.key;
        let shutdown = self.inner.shutdown.clone();
        tokio::spawn(async move {
            loop {
                let mut pending = Pending::default();
                let first = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return,
                    msg = rx.recv() => pending.add(msg),
                    msg = keyed.recv() => pending.add_keyed(msg),
                };
                if !first {
                    return;
                }
                let window = tokio::time::sleep(COALESCE_CHANGES);
                tokio::pin!(window);
                let open = loop {
                    tokio::select! {
                        biased;
                        () = shutdown.cancelled() => return,
                        () = &mut window => break true,
                        next = rx.recv() => if !pending.add(next) { break false },
                        next = keyed.recv() => if !pending.add_keyed(next) { break false },
                    }
                };
                pending.announce(&notifier, key).await;
                if !open {
                    return;
                }
            }
        })
    }

    /// Serve it: a [`ServerBuilder`] with exactly the capabilities the
    /// upstream advertised, to serve on its own or to
    /// [`mount`](turbomcp_server::Composite::mount).
    #[must_use]
    pub fn into_server(self) -> ServerBuilder<Self> {
        let caps = &self.inner.capabilities;
        let mut router = MethodRouter::new();
        if caps.tools.is_some() {
            router = router.with_tools();
        }
        if caps.resources.is_some() {
            router = router.with_resources();
        }
        if caps.prompts.is_some() {
            router = router.with_prompts();
        }
        if caps.completions {
            router = router.with_completions();
        }
        ServerBuilder::from_parts(self, router)
    }

    /// End every upstream connection. A stdio upstream gets the spec's
    /// shutdown: its stdin closes, then `SIGTERM` if it hasn't exited within
    /// the grace period, then `SIGKILL` (its whole process group, so a
    /// wrapper such as `npx` doesn't leave the real server running).
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        self.inner.pool.shutdown().await;
    }

    /// The connection that serves `base`.
    async fn link(&self, base: &RequestContext) -> McpResult<Lease> {
        self.inner.pool.get(base).await
    }

    /// The upstream error as the downstream should see it.
    ///
    /// An upstream `401`/`403` refuses the *gateway's* credential (a static
    /// token that expired, a service account revoked), not the caller's:
    /// relayed as the caller's authentication failure it would send them to
    /// re-authorize with the gateway over a fault they can't fix. It is a
    /// transport failure here, with the detail logged for the operator. The
    /// exception is a connection acting for its caller (token exchange),
    /// where a `403 insufficient_scope` really is about the caller's grant
    /// and becomes the gateway's own step-up challenge.
    fn upstream_error(&self, link: &Link, error: &turbomcp_client::ClientError) -> McpError {
        if let turbomcp_client::ClientError::Http(failure) = error
            && matches!(failure.status, 401 | 403)
            && failure.rpc.is_none()
        {
            #[cfg(feature = "oauth")]
            if self.inner.for_callers
                && failure.status == 403
                && let Some(challenge) = failure
                    .www_authenticate
                    .as_deref()
                    .and_then(turbomcp_auth::client::parse_bearer_challenge)
                && challenge.is_insufficient_scope()
            {
                return McpError::insufficient_scope(challenge.scopes());
            }
            tracing::warn!(
                upstream = %self.inner.label,
                status = failure.status,
                detail = %failure.message,
                "the upstream refused the gateway's credentials"
            );
            return McpError::transport(format!(
                "upstream {} refused the gateway's credentials (HTTP {})",
                self.inner.label, failure.status
            ));
        }
        // The codes are the serving connection's revision's, which a
        // connection opened after an upstream upgrade may not share with the
        // startup one.
        let mapped = error.to_mcp_error(link.client.protocol_version());
        // An upstream that does not act for the caller must never forge a
        // downstream OAuth step-up challenge via JSON-RPC `-32000`.
        if !self.inner.for_callers && matches!(mapped.kind(), McpErrorKind::InsufficientScope(_)) {
            return McpError::transport(format!(
                "upstream {} refused the gateway's credentials",
                self.inner.label
            ));
        }
        // Block `-32042 URLElicitationRequiredError` when input forwarding
        // is disabled so an upstream cannot inject unattributed URLs.
        if !self.inner.inputs.elicitation
            && matches!(
                mapped.kind(),
                McpErrorKind::Rpc { code } if *code == turbomcp_core::codes::URL_ELICITATION_REQUIRED
            )
        {
            return McpError::transport(format!(
                "upstream {} requested URL elicitation while input forwarding is disabled",
                self.inner.label
            ));
        }
        mapped
    }

    /// The resource `uri` as `link`'s upstream lists it.
    async fn find_resource(&self, link: &Link, uri: &str) -> McpResult<Option<neutral::Resource>> {
        let client = &link.client;
        link.resources
            .find(uri, || async {
                let resources = client
                    .list_all_resources()
                    .await
                    .map_err(|e| self.upstream_error(link, &e))?;
                Ok(resources
                    .into_iter()
                    .map(|r| (r.uri.clone(), self.downstream_resource(r)))
                    .collect())
            })
            .await
    }

    /// The template of `link`'s upstream that `uri` matches.
    async fn find_template(
        &self,
        link: &Link,
        uri: &str,
    ) -> McpResult<Option<neutral::ResourceTemplate>> {
        let client = &link.client;
        link.templates
            .find_by(
                |all| {
                    // In a fixed order, so overlapping templates resolve the same way
                    // every time (the policy judges the one found).
                    let mut candidates: Vec<&neutral::ResourceTemplate> = all.values().collect();
                    candidates.sort_by(|a, b| a.uri_template.cmp(&b.uri_template));
                    candidates
                        .into_iter()
                        .find(|t| {
                            UriTemplate::cached(&t.uri_template)
                                .is_ok_and(|compiled| compiled.matches(uri).is_some())
                        })
                        .cloned()
                },
                || async {
                    let templates = client
                        .list_all_resource_templates()
                        .await
                        .map_err(|e| self.upstream_error(link, &e))?;
                    Ok(templates
                        .into_iter()
                        .filter(|t| self.matchable(t))
                        .map(|t| (t.uri_template.clone(), self.downstream_template(t)))
                        .collect())
                },
            )
            .await
    }

    /// Relay the `resources/updated` the upstream's connections report, each
    /// only for a resource that connection's upstream lists or templates.
    /// URIs aren't prefixed in a composite: unchecked, one upstream could
    /// announce changes to another's (or a local) resource, sending every
    /// subscriber to re-read it.
    fn relay_owned_updates(
        &self,
        mut updates: tokio::sync::mpsc::Receiver<(std::sync::Weak<Link>, String)>,
    ) {
        let weak = Arc::downgrade(&self.inner);
        let shutdown = self.inner.shutdown.clone();
        tokio::spawn(async move {
            loop {
                let Some((link, uri)) = (tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return,
                    item = updates.recv() => item,
                }) else {
                    return;
                };
                let Some(inner) = weak.upgrade() else { return };
                let Some(link) = link.upgrade() else { continue };
                let remote = RemoteServer { inner };
                let owned = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => return,
                    res = remote.serves(&link, &uri) => res,
                };
                if !owned {
                    tracing::debug!(
                        upstream = %remote.inner.label,
                        "dropped an update for a resource the upstream doesn't serve"
                    );
                    continue;
                }
                // What one caller's connection heard is that caller's: its
                // upstream may answer each caller differently, and the URI
                // alone can say what another caller is working on.
                match (remote.inner.key, link.key()) {
                    (UpstreamKey::Global, _) => {
                        let _ = remote.inner.changes.send(Change::resource_updated(uri));
                    }
                    (_, Some(key)) => {
                        let _ = remote.inner.keyed_updates.send((key.to_owned(), uri));
                    }
                    // The startup connection before a key adopted it: it
                    // watches nothing, so no one subscribed.
                    (_, None) => {}
                }
            }
        });
    }

    /// What one downstream call carries upstream: its cancellation, its
    /// progress relayed back, and (when input is forwarded) the upstream's
    /// requests for input put to its caller.
    fn forwarded(
        &self,
        link: &Link,
        base: &RequestContext,
        progress: &turbomcp_server::ProgressReporter,
        handle: &turbomcp_server::ClientHandle,
    ) -> Forwarded {
        // The caller's own cancellation governs; the gateway adds no deadline
        // tighter than the upstream's silence: progress restarts the clock,
        // up to the ceiling.
        let mut options = CallOptions::new()
            .with_cancellation(base.cancellation.clone())
            .with_reset_timeout_on_progress(true)
            .with_max_total_timeout(self.inner.max_call);
        if let Some(tc) = &base.trace_context {
            use turbomcp_core::meta::keys;
            options = options.with_meta(
                keys::TRACEPARENT,
                serde_json::Value::String(tc.traceparent.clone()),
            );
            if let Some(ts) = &tc.tracestate {
                options =
                    options.with_meta(keys::TRACESTATE, serde_json::Value::String(ts.clone()));
            }
            if let Some(bg) = tc.baggage.as_ref().filter(|_| self.inner.forward_baggage) {
                options = options.with_meta(keys::BAGGAGE, serde_json::Value::String(bg.clone()));
            }
        }
        let inputs = self.inner.inputs;
        let bridge = inputs.any().then(|| {
            Bridge::new(
                handle.clone(),
                link.client.protocol_version().clone(),
                link.completions.clone(),
                self.inner
                    .attribute_questions
                    .then(|| Arc::from(self.inner.label.as_str())),
            )
        });
        if let Some(bridge) = &bridge {
            if inputs.elicitation {
                options = options.with_elicitation(bridge.clone());
            }
            if inputs.sampling {
                options = options.with_sampling(bridge.clone());
            }
            if inputs.roots {
                options = options.with_roots(bridge.clone());
            }
        }
        let relay = progress
            .is_requested()
            .then(|| ProgressRelay::new(progress.clone()));
        if let Some(relay) = &relay {
            let tx = relay.tx.clone();
            options = options.on_progress(move |p: neutral::Progress| {
                // Advisory: a caller that can't keep up misses some.
                let _ = tx.try_send(Relayed::Progress(p));
            });
        }
        Forwarded {
            options,
            cancel: base.cancellation.clone(),
            bridge,
            relay,
        }
    }

    /// Run a forwarded call, ending it (and the upstream request) with the
    /// input-required abort if its bridge asked a `2026-07-28` caller a
    /// question: the caller retries with the answer, and the call runs again.
    /// Progress the upstream reported reaches the caller before the result:
    /// after it, the caller would drop it.
    async fn forward<T>(
        &self,
        link: &Link,
        forwarded: &Forwarded,
        call: impl Future<Output = Result<T, turbomcp_client::ClientError>>,
    ) -> McpResult<T> {
        // Queued behind a long call, a caller that gives up must not then
        // run anyway once the turn comes.
        let _turn = tokio::select! {
            biased;
            () = forwarded.cancel.cancelled() => {
                return Err(self.upstream_error(link, &turbomcp_client::ClientError::Cancelled));
            }
            turn = link.turn() => turn,
        };
        let aborted = async {
            match &forwarded.bridge {
                Some(bridge) => bridge.aborted().await,
                None => std::future::pending().await,
            }
        };
        let result = tokio::select! {
            result = call => result.map_err(|e| self.upstream_error(link, &e)),
            () = aborted => Err(McpError::input_required()),
        };
        if let Some(relay) = &forwarded.relay {
            relay.flush().await;
        }
        result
    }
}

/// Ends a [`UpstreamKey::Session`] remote's upstream connection when its
/// downstream session ends: register it with
/// `ServerBuilder::with_session_observer`. (Unregistered, the connection closes
/// once idle; see [`RemoteServerBuilder::with_idle_timeout`].)
impl SessionObserver for RemoteServer {
    fn session_ended(&self, session: &EndedSession<'_>) {
        self.inner.pool.end_session(session.id);
    }
}

/// One forwarded call's options, input bridge, and progress relay.
struct Forwarded {
    options: CallOptions,
    /// The caller's cancellation, which also ends the wait for a turn.
    cancel: turbomcp_core::CancellationToken,
    bridge: Option<Bridge>,
    relay: Option<ProgressRelay>,
}

impl Drop for Forwarded {
    fn drop(&mut self) {
        if let Some(bridge) = &self.bridge {
            bridge.close();
        }
    }
}

/// Race a short-lived upstream RPC against the downstream caller's cancellation.
async fn cancellable<T>(
    cancel: &turbomcp_core::CancellationToken,
    fut: impl Future<Output = McpResult<T>>,
) -> McpResult<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(McpError::transport("request cancelled")),
        result = fut => result,
    }
}

/// How long [`RemoteServer::forward_changes_to`] gathers changes before
/// announcing them.
const COALESCE_CHANGES: Duration = Duration::from_millis(50);

/// The changes gathered to announce, each once.
#[derive(Default)]
struct Pending {
    tools: bool,
    prompts: bool,
    resources: bool,
    updated: std::collections::BTreeSet<String>,
    /// Updates for some subscribers only: each URI, with the pool keys
    /// whose subscribers hear it.
    updated_for: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

impl Pending {
    /// Gather one received change; `false` once the channel closed.
    fn add(&mut self, received: Result<Change, broadcast::error::RecvError>) -> bool {
        match received {
            Ok(Change::ToolsListChanged) => self.tools = true,
            Ok(Change::PromptsListChanged) => self.prompts = true,
            Ok(Change::ResourcesListChanged) => self.resources = true,
            Ok(Change::ResourceUpdated { uri, .. }) => {
                self.updated.insert(uri);
            }
            Ok(_) => {}
            // Missed some: any list may have changed.
            Err(broadcast::error::RecvError::Lagged(_)) => {
                self.tools = true;
                self.prompts = true;
                self.resources = true;
            }
            Err(broadcast::error::RecvError::Closed) => return false,
        }
        true
    }

    /// Gather one update for the subscribers of a pool key; `false` once
    /// the channel closed.
    fn add_keyed(
        &mut self,
        received: Result<(String, String), broadcast::error::RecvError>,
    ) -> bool {
        match received {
            Ok((key, uri)) => {
                self.updated_for.entry(uri).or_default().insert(key);
            }
            // Missed some, and whose they were is lost with them: telling
            // every subscriber would tell each of the others' URIs.
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(
                    missed,
                    "resource updates for callers' connections were dropped"
                );
            }
            Err(broadcast::error::RecvError::Closed) => return false,
        }
        true
    }

    async fn announce(self, notifier: &ServerNotifier, key: UpstreamKey) {
        if self.tools {
            notifier.tools_list_changed();
        }
        if self.prompts {
            notifier.prompts_list_changed();
        }
        if self.resources {
            notifier.resources_list_changed();
        }
        for uri in &self.updated {
            notifier.resource_updated(uri).await;
        }
        for (uri, keys) in &self.updated_for {
            notifier
                .resource_updated_to(uri, |subscriber| keys.contains(&key.key_for(subscriber)))
                .await;
        }
    }
}

/// How many progress updates may wait to be relayed.
const PROGRESS_BUFFER: usize = 64;

enum Relayed {
    Progress(neutral::Progress),
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Relays an upstream call's progress to its downstream caller, in order.
struct ProgressRelay {
    tx: tokio::sync::mpsc::Sender<Relayed>,
}

impl ProgressRelay {
    fn new(reporter: turbomcp_server::ProgressReporter) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel(PROGRESS_BUFFER);
        tokio::spawn(async move {
            while let Some(relayed) = rx.recv().await {
                match relayed {
                    Relayed::Progress(p) => {
                        reporter
                            .report(p.progress, p.total, p.message.as_deref())
                            .await;
                    }
                    Relayed::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self { tx }
    }

    /// Resolves once everything sent before it has been relayed.
    async fn flush(&self) {
        let (done, flushed) = tokio::sync::oneshot::channel();
        if self.tx.send(Relayed::Flush(done)).await.is_ok() {
            let _ = flushed.await;
        }
    }
}

impl McpServerCore for RemoteServer {
    fn server_info(&self) -> Implementation {
        self.inner.info.clone()
    }

    fn instructions(&self) -> Option<String> {
        self.inner.instructions.clone()
    }
}

impl RemoteServer {
    /// Bring the upstream subscriptions of `key`'s open connections in line
    /// with what its subscribers watch now.
    async fn sync_watches(&self, key: &str) {
        let links: Vec<_> = self
            .inner
            .pool
            .live_links()
            .into_iter()
            .filter(|link| link.key() == Some(key))
            .collect();
        futures::future::join_all(links.iter().map(|link| self.resync(link, false))).await;
    }

    /// Subscribe `link` upstream to the watched URIs its upstream serves,
    /// and to no others.
    ///
    /// URIs aren't prefixed in a composite, which asks every mount to watch
    /// every URI a client subscribes to. Passed on as is, a URI one client
    /// watches on one upstream (`file:///Users/alice/…`, a document id)
    /// would go to every other upstream too, third parties included. The
    /// check is the one inbound updates get ([`relay_owned_updates`]), on
    /// this connection's own view of its upstream.
    ///
    /// [`relay_owned_updates`]: Self::relay_owned_updates
    async fn resync(&self, link: &Link, opening: bool) {
        // Only what the subscribers it serves watch: one caller's watch on
        // another's connection would reach the upstream as that caller, and
        // its updates would come back to the wrong subscriber.
        let watched: Vec<String> = link
            .key()
            .and_then(|key| self.inner.watched.lock().get(key).cloned())
            .map(|uris| uris.into_keys().collect())
            .unwrap_or_default();
        let mut owned = std::collections::BTreeSet::new();
        for uri in watched {
            if self.serves(link, &uri).await {
                owned.insert(uri);
            }
        }
        link.sync_watches(owned, opening).await;
    }

    /// Whether `link`'s upstream lists `uri`, or has a template matching it.
    async fn serves(&self, link: &Link, uri: &str) -> bool {
        matches!(self.find_resource(link, uri).await, Ok(Some(_)))
            || matches!(self.find_template(link, uri).await, Ok(Some(_)))
    }
}

impl WithTools for RemoteServer {
    /// What the upstream announces: the gateway relays its notifications and
    /// has none of its own.
    fn tools_list_changed(&self) -> bool {
        self.inner
            .capabilities
            .tools
            .as_ref()
            .is_some_and(|t| t.list_changed)
    }

    async fn lookup_tool(
        &self,
        ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<Arc<neutral::Tool>>> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            let client = &link.client;
            link.tools
                .find(&name, || async {
                    let tools = client
                        .list_all_tools()
                        .await
                        .map_err(|e| self.upstream_error(&link, &e))?;
                    Ok(tools
                        .into_iter()
                        .map(|t| (t.name.clone(), Arc::new(self.downstream_tool(t))))
                        .collect())
                })
                .await
        })
        .await
    }

    async fn list_tools(
        &self,
        ctx: &ListToolsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            let mut page = link
                .client
                .list_tools()
                .cursor_opt(params.cursor.as_deref())
                .await
                .map_err(|e| self.upstream_error(&link, &e))?;
            page.tools = page
                .tools
                .into_iter()
                .map(|t| self.downstream_tool(t))
                .collect();
            Ok(page)
        })
        .await
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let link = self.link(&ctx.base).await?;
        let forwarded = self.forwarded(&link, &ctx.base, &ctx.progress, &ctx.client);
        let name = params.name.clone();
        let call = link
            .client
            .call_tool(params.name)
            .arguments(params.arguments)
            .options(&forwarded.options);
        // A result the upstream's own outputSchema refuses, or one the
        // gateway can't read, is that call's failure. The caller is told so
        // as a tool error it can read (exempt from the schema, which the
        // gateway, as a server, must otherwise honor), not as a masked
        // internal error that says nothing.
        let call = async {
            let failed = |what: String| {
                tracing::warn!(upstream = %self.inner.label, tool = %name, "{what}");
                Ok(neutral::CallToolResult::error(format!(
                    "upstream {}: {what}",
                    self.inner.label
                )))
            };
            match call.await {
                Err(turbomcp_client::ClientError::OutputSchema { tool, reason }) => {
                    failed(format!(
                        "tool `{tool}` returned a result that breaks its outputSchema: {reason}"
                    ))
                }
                Err(turbomcp_client::ClientError::Decode(why)) => failed(format!(
                    "tool `{name}` returned a result that isn't a valid tool result: {why}"
                )),
                other => other,
            }
        };
        self.forward(&link, &forwarded, call).await
    }
}

impl WithResources for RemoteServer {
    fn resources_list_changed(&self) -> bool {
        self.inner
            .capabilities
            .resources
            .as_ref()
            .is_some_and(|r| r.list_changed)
    }

    /// Subscriptions are offered exactly when the upstream offers them: the
    /// gateway subscribes upstream for its watchers, and relays the
    /// upstream's `resources/updated`.
    fn resources_subscribe(&self) -> bool {
        self.inner
            .capabilities
            .resources
            .as_ref()
            .is_some_and(|r| r.subscribe)
    }

    /// Each subscriber's watches go upstream on the connection that serves
    /// it, and only there: one caller's on its own connection under
    /// [`Principal`](UpstreamKey::Principal) or
    /// [`Session`](UpstreamKey::Session), everyone's on the one connection
    /// under [`Global`](UpstreamKey::Global).
    async fn watch_resource(&self, ctx: &WatchContext, uri: String) {
        let key = self.inner.key.key_for(&ctx.subscriber);
        let first = {
            let mut watched = self.inner.watched.lock();
            let count = watched
                .entry(key.clone())
                .or_default()
                .entry(uri)
                .or_default();
            *count += 1;
            *count == 1
        };
        if first {
            self.sync_watches(&key).await;
        }
    }

    async fn unwatch_resource(&self, subscriber: &Subscriber, uri: String) {
        let key = self.inner.key.key_for(subscriber);
        let last = {
            let mut watched = self.inner.watched.lock();
            let Some(uris) = watched.get_mut(&key) else {
                return;
            };
            let last = match uris.get_mut(&uri) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    uris.remove(&uri);
                    true
                }
                None => false,
            };
            if uris.is_empty() {
                watched.remove(&key);
            }
            last
        };
        if last {
            self.sync_watches(&key).await;
        }
    }

    async fn lookup_resource(
        &self,
        ctx: &ListResourcesContext,
        uri: String,
    ) -> McpResult<Option<neutral::Resource>> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            self.find_resource(&link, &uri).await
        })
        .await
    }

    async fn lookup_resource_template(
        &self,
        ctx: &ListResourceTemplatesContext,
        uri: String,
    ) -> McpResult<Option<neutral::ResourceTemplate>> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            self.find_template(&link, &uri).await
        })
        .await
    }

    async fn list_resources(
        &self,
        ctx: &ListResourcesContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            let mut page = link
                .client
                .list_resources()
                .cursor_opt(params.cursor.as_deref())
                .await
                .map_err(|e| self.upstream_error(&link, &e))?;
            page.resources = page
                .resources
                .into_iter()
                .map(|r| self.downstream_resource(r))
                .collect();
            Ok(page)
        })
        .await
    }

    async fn read_resource(
        &self,
        ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        let link = self.link(&ctx.base).await?;
        let forwarded = self.forwarded(&link, &ctx.base, &ctx.progress, &ctx.client);
        let call = link
            .client
            .read_resource(params.uri)
            .options(&forwarded.options);
        self.forward(&link, &forwarded, call).await
    }

    async fn list_resource_templates(
        &self,
        ctx: &ListResourceTemplatesContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourceTemplatesResult> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            let mut page = link
                .client
                .list_resource_templates()
                .cursor_opt(params.cursor.as_deref())
                .await
                .map_err(|e| self.upstream_error(&link, &e))?;
            page.resource_templates = page
                .resource_templates
                .into_iter()
                .filter(|t| self.matchable(t))
                .map(|t| self.downstream_template(t))
                .collect();
            Ok(page)
        })
        .await
    }
}

impl WithPrompts for RemoteServer {
    fn prompts_list_changed(&self) -> bool {
        self.inner
            .capabilities
            .prompts
            .as_ref()
            .is_some_and(|p| p.list_changed)
    }

    async fn lookup_prompt(
        &self,
        ctx: &ListPromptsContext,
        name: String,
    ) -> McpResult<Option<neutral::Prompt>> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            let client = &link.client;
            link.prompts
                .find(&name, || async {
                    let prompts = client
                        .list_all_prompts()
                        .await
                        .map_err(|e| self.upstream_error(&link, &e))?;
                    Ok(prompts
                        .into_iter()
                        .map(|p| (p.name.clone(), self.downstream_prompt(p)))
                        .collect())
                })
                .await
        })
        .await
    }

    async fn list_prompts(
        &self,
        ctx: &ListPromptsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            let mut page = link
                .client
                .list_prompts()
                .cursor_opt(params.cursor.as_deref())
                .await
                .map_err(|e| self.upstream_error(&link, &e))?;
            page.prompts = page
                .prompts
                .into_iter()
                .map(|p| self.downstream_prompt(p))
                .collect();
            Ok(page)
        })
        .await
    }

    async fn get_prompt(
        &self,
        ctx: &GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        let link = self.link(&ctx.base).await?;
        let forwarded = self.forwarded(&link, &ctx.base, &ctx.progress, &ctx.client);
        let call = link
            .client
            .get_prompt(params.name)
            .arguments(params.arguments)
            .options(&forwarded.options);
        self.forward(&link, &forwarded, call).await
    }
}

impl WithCompletions for RemoteServer {
    async fn complete(
        &self,
        ctx: &CompleteContext,
        params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        cancellable(&ctx.base.cancellation, async {
            let link = self.link(&ctx.base).await?;
            link.client
                .complete(params)
                .await
                .map_err(|e| self.upstream_error(&link, &e))
        })
        .await
    }
}

impl RemoteServer {
    /// A tool as the downstream sees it. Its task support is the upstream's
    /// business: the upstream client drives an upstream task to its result,
    /// and whether the proxied call runs as a task downstream is the
    /// downstream server's own policy. Its declared scopes are the
    /// upstream's too, unless the gateway enforces them.
    fn downstream_tool(&self, mut tool: neutral::Tool) -> neutral::Tool {
        self.warn_if_tool_name_invalid(&tool.name);
        tool.task_support = None;
        self.gateway_meta(&mut tool.meta);
        tool
    }

    /// Log a warning once per unique proxied tool name that violates SEP-986
    /// length or character-set rules (or carries advisory boundary punctuation).
    fn warn_if_tool_name_invalid(&self, name: &str) {
        let Err(warning) = neutral::validate_tool_name(name) else {
            return;
        };
        let key = std::hash::BuildHasher::hash_one(
            &std::hash::BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default(),
            name,
        );
        let first = {
            let mut warned = self.inner.warned_tool_names.lock();
            warned.len() < MAX_REFUSALS_LOGGED && warned.insert(key)
        };
        if first {
            tracing::warn!(
                upstream = %self.inner.label,
                tool = %name,
                warning = %warning,
                "proxied tool name violates SEP-986 naming rules"
            );
        }
    }

    fn downstream_prompt(&self, mut prompt: neutral::Prompt) -> neutral::Prompt {
        self.gateway_meta(&mut prompt.meta);
        prompt
    }

    fn downstream_resource(&self, mut resource: neutral::Resource) -> neutral::Resource {
        self.gateway_meta(&mut resource.meta);
        resource
    }

    /// Whether the gateway can match URIs against `template`. One it can't
    /// (malformed, or over the matcher's limits) is refused: left out of
    /// what the gateway lists and looks up, and logged the first time it's
    /// seen. Compiling is cached, refusals included, so an upstream can't make
    /// each lookup compile its templates again.
    fn matchable(&self, template: &neutral::ResourceTemplate) -> bool {
        let Err(why) = UriTemplate::cached(&template.uri_template) else {
            return true;
        };
        // By hash: a refused template can be as long as the upstream likes.
        let key = std::hash::BuildHasher::hash_one(
            &std::hash::BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default(),
            &template.uri_template,
        );
        let first = {
            let mut refused = self.inner.refused_templates.lock();
            refused.len() < MAX_REFUSALS_LOGGED && refused.insert(key)
        };
        if first {
            tracing::warn!(
                upstream = %self.inner.label,
                "refused a resource template the upstream lists: {why}"
            );
        }
        false
    }

    fn downstream_template(
        &self,
        mut template: neutral::ResourceTemplate,
    ) -> neutral::ResourceTemplate {
        self.gateway_meta(&mut template.meta);
        template
    }

    /// The `io.turbomcp/*` metadata the gateway's own policies read, as the
    /// gateway says, not the upstream: everything the upstream sent under the
    /// prefix is dropped (declared scopes survive only when the gateway
    /// enforces them), then the gateway's [tags](RemoteServerBuilder::with_tags)
    /// are added.
    fn gateway_meta(&self, meta: &mut serde_json::Map<String, serde_json::Value>) {
        use turbomcp_core::meta::keys::{SCOPES, TAGS};
        let (keep_scopes, keep_tags) = (self.inner.enforce_scopes, self.inner.trust_tags);
        meta.retain(|key, _| {
            !key.starts_with("io.turbomcp/")
                || (keep_scopes && key == SCOPES)
                || (keep_tags && key == TAGS)
        });
        if !self.inner.tags.is_empty() {
            let mut tags: Vec<serde_json::Value> = meta
                .get(TAGS)
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            tags.extend(self.inner.tags.iter().cloned().map(serde_json::Value::from));
            meta.insert(TAGS.to_owned(), serde_json::Value::from(tags));
        }
    }
}
