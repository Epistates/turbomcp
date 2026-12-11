//! [`Composite`]: build one MCP server out of several, each mounted either under
//! a prefix or flat.
//!
//! ```no_run
//! # use turbomcp_server::{Composite, McpServerCore};
//! # use turbomcp_core::{Implementation, McpResult};
//! # #[derive(Clone)] struct Weather;
//! # impl McpServerCore for Weather { fn server_info(&self) -> Implementation { Implementation::new("w", "1") } }
//! # #[derive(Clone)] struct News;
//! # impl McpServerCore for News { fn server_info(&self) -> Implementation { Implementation::new("n", "1") } }
//! # fn f() -> McpResult<()> {
//! use turbomcp_server::IntoServerBuilder;
//!
//! let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
//!     .mount("weather", Weather.into_server())?
//!     .mount("news", News.into_server())?
//!     .into_server()          // -> ServerBuilder<CompositeServer>
//!     .build();               // -> the tower::Service, as usual
//! # Ok(()) }
//! ```
//!
//! # Two kinds of mount
//!
//! [`mount`](Composite::mount) namespaces: `weather__forecast`. Use it for
//! optional or third-party servers, where a caller seeing which vertical a tool
//! came from is a feature, and where a clash with something else in the process
//! is a real risk.
//!
//! [`mount_flat`](Composite::mount_flat) does not rename anything. Use it to
//! assemble one public catalogue out of several servers — splitting a large
//! server into focused ones without breaking any client, since `read_note` stays
//! `read_note`. That is the only way to decompose an existing server without a
//! breaking change, so it is the right default for a server's *own* components
//! and the wrong one for anything it merely hosts.
//!
//! They compose: a composite can carry a flat core and prefixed plugins at once.
//!
//! The trade is collisions. Prefixing makes them impossible; flat mounting makes
//! them **detected** — two mounts exposing one name fails the list that would
//! have shown both, naming the servers involved, because the protocol gives a
//! client no way to disambiguate two identical names and silently dropping one
//! would be worse. [`preflight`](CompositeServer::preflight) runs that check
//! ahead of a first request.
//!
//! # What gets namespaced, and what doesn't
//!
//! **A prefixed mount's tools and prompts are prefixed** — `weather__forecast`,
//! `news__headlines`.
//! Their names are flat, short, and chosen without knowing what else the process
//! will serve, so collisions are likely; prefixing makes them impossible. The
//! separator is [`Composite::DEFAULT_SEPARATOR`] (`__`), configurable with
//! [`with_separator`](Composite::with_separator). Not `.`: the spec's name charset allows
//! it, but the Anthropic and OpenAI tool APIs accept only
//! `[a-zA-Z0-9_-]{1,64}`, so a dotted name breaks the moment a host hands the
//! catalogue to a model. A mount prefix may not contain the separator (or end
//! with part of it), which keeps the split back to `(mount, name)`
//! unambiguous.
//!
//! **Resource URIs are left alone.** A URI is already a namespace — scheme plus
//! authority — and it is a globally meaningful identifier a client may hand
//! elsewhere; rewriting it makes it a lie. (v3 mounted them as
//! `{prefix}://{original_uri}`, which for `config://app` under prefix `weather`
//! produces `weather://config://app`.) So two mounts claiming one URI is a real
//! ambiguity, and [`list_resources`](CompositeServer::list_resources) reports it
//! rather than silently letting one shadow the other — the same rule the
//! `#[server]` macro enforces at compile time within a single server.
//!
//! # What a mount does not bring with it
//!
//! [`mount`](Composite::mount) takes a [`ServerBuilder`] because that is where a
//! server's *capabilities* are registered — `Weather.into_server()` already
//! knows Weather has tools and no prompts. Everything else a `ServerBuilder`
//! configures (tasks, session and task backends, extensions, cache policy, the
//! MRTR state key) is dispatcher-level: there is one dispatcher, and it is the
//! composite's. Setting any of them on a mounted builder is rejected rather than
//! ignored.
//!
//! # Pagination
//!
//! A cursor only means something to the server that minted it, so the composite
//! mints its own — `{mount}:{that mount's cursor}`, where `{mount}` is the
//! prefix, or `#{index}` for a flat mount since `#` is outside the prefix
//! charset — and hands each mount only a cursor it issued. A page walks the
//! mounts in order and ends at the first
//! one reporting another page of its own, so no mount's `next_cursor` is
//! dropped and a page may span several mounts. A cursor the composite did not
//! issue, or one naming a mount that is no longer there, is refused rather than
//! quietly restarting from the beginning.
//!
//! Likewise a mount's `supported_versions()` does not narrow the composite's.
//! Handlers are version-neutral, so a sub-server pinned to one revision is not
//! protected by that pin once it is mounted — the composite's dispatcher owns
//! wire rendering. Mounting a narrower server is an error naming the fix: pin
//! the composite with [`protocols`](Composite::with_protocols).

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::future::BoxFuture;

use turbomcp_core::{
    Implementation, McpError, McpErrorKind, McpResult, ProtocolVersion, RequestContext,
};
use turbomcp_protocol::neutral;

use crate::builder::ServerBuilder;
use crate::context::{
    CallToolContext, CompleteContext, GetPromptContext, ListPromptsContext,
    ListResourceTemplatesContext, ListResourcesContext, ListToolsContext, ReadResourceContext,
    WatchContext,
};
use crate::router::MethodRouter;
use crate::subscriptions::{Subscriber, WatchEvent};
use crate::traits::{McpServerCore, WithCompletions, WithPrompts, WithResources, WithTools};

/// The name length the Anthropic and OpenAI tool APIs accept, under the spec's
/// own limit. A composed name over it is served, with a warning.
const MODEL_API_TOOL_NAME: usize = 64;

/// The separator inside a composite pagination cursor,
/// `{prefix}:{the mount's own cursor}`.
///
/// A prefix is `[A-Za-z0-9_-]+` (see [`validate_prefix`]) so it can never
/// contain `:`, which makes the split back to `(mount, own cursor)`
/// unambiguous however the mount chose to encode its half.
const CURSOR_SEP: char = ':';

/// The spec's upper bound on a tool name (`server/tools`, both revisions).
const MAX_TOOL_NAME: usize = 128;

// ---- type erasure ------------------------------------------------------------

/// The object-safe view of a mounted server: its capability set plus one
/// dispatch method per RPC, each `None` when that capability is not registered.
///
/// This exists because the capability traits use `impl Future` returns and so
/// are not dyn-compatible. [`MethodRouter`] has already erased the trait bounds
/// into stored closures, so a mount is just `(server, router)` with the server
/// type erased too.
trait Mounted: Send + Sync + 'static {
    fn has_tools(&self) -> bool;
    fn has_resources(&self) -> bool;
    fn has_prompts(&self) -> bool;
    fn has_completions(&self) -> bool;
    fn has_logging(&self) -> bool;
    fn capability_flags(&self) -> crate::router::CapabilityFlags;
    fn watch(&self, event: WatchEvent) -> Option<BoxFuture<'static, ()>>;
    fn on_initialize(&self, ctx: crate::InitializeContext) -> BoxFuture<'static, McpResult<()>>;
    fn on_cancelled(
        &self,
        ctx: &crate::CancelledContext,
        request_id: &turbomcp_core::RequestId,
        reason: Option<&str>,
    );

    fn list_tools(
        &self,
        ctx: ListToolsContext,
        params: neutral::ListParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ListToolsResult>>>;
    fn call_tool(
        &self,
        ctx: CallToolContext,
        params: neutral::CallToolParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::CallToolResult>>>;
    fn lookup_tool(
        &self,
        ctx: ListToolsContext,
        name: String,
    ) -> Option<BoxFuture<'static, McpResult<Option<Arc<neutral::Tool>>>>>;
    fn list_resources(
        &self,
        ctx: ListResourcesContext,
        params: neutral::ListParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ListResourcesResult>>>;
    fn read_resource(
        &self,
        ctx: ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ReadResourceResult>>>;
    fn lookup_resource(
        &self,
        ctx: ListResourcesContext,
        uri: String,
    ) -> Option<BoxFuture<'static, McpResult<Option<neutral::Resource>>>>;
    fn lookup_resource_template(
        &self,
        ctx: ListResourceTemplatesContext,
        uri: String,
    ) -> Option<BoxFuture<'static, McpResult<Option<neutral::ResourceTemplate>>>>;
    fn list_resource_templates(
        &self,
        ctx: ListResourceTemplatesContext,
        params: neutral::ListParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ListResourceTemplatesResult>>>;
    fn list_prompts(
        &self,
        ctx: ListPromptsContext,
        params: neutral::ListParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ListPromptsResult>>>;
    fn get_prompt(
        &self,
        ctx: GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::GetPromptResult>>>;
    fn lookup_prompt(
        &self,
        ctx: ListPromptsContext,
        name: String,
    ) -> Option<BoxFuture<'static, McpResult<Option<neutral::Prompt>>>>;
    fn complete(
        &self,
        ctx: CompleteContext,
        params: neutral::CompleteParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::CompleteResult>>>;
}

/// A concrete server plus its router, with the server type erased.
struct Erased<S> {
    server: S,
    router: MethodRouter<S>,
}

/// Forward one [`Mounted`] method to the matching `MethodRouter::dispatch_*`.
macro_rules! forward {
    ($name:ident, $dispatch:ident, $ctx:ty, $params:ty, $result:ty) => {
        fn $name(
            &self,
            ctx: $ctx,
            params: $params,
        ) -> Option<BoxFuture<'static, McpResult<$result>>> {
            self.router.$dispatch(self.server.clone(), ctx, params)
        }
    };
}

impl<S: McpServerCore> Mounted for Erased<S> {
    fn has_tools(&self) -> bool {
        self.router.has_tools()
    }
    fn has_resources(&self) -> bool {
        self.router.has_resources()
    }
    fn has_prompts(&self) -> bool {
        self.router.has_prompts()
    }
    fn has_completions(&self) -> bool {
        self.router.has_completions()
    }
    fn has_logging(&self) -> bool {
        self.router.has_logging()
    }
    fn capability_flags(&self) -> crate::router::CapabilityFlags {
        self.router.capability_flags(&self.server)
    }
    fn watch(&self, event: WatchEvent) -> Option<BoxFuture<'static, ()>> {
        self.router.dispatch_watch(self.server.clone(), event)
    }
    fn on_initialize(&self, ctx: crate::InitializeContext) -> BoxFuture<'static, McpResult<()>> {
        let server = self.server.clone();
        Box::pin(async move { server.on_initialize(&ctx).await })
    }
    fn on_cancelled(
        &self,
        ctx: &crate::CancelledContext,
        request_id: &turbomcp_core::RequestId,
        reason: Option<&str>,
    ) {
        self.server.on_cancelled(ctx, request_id, reason);
    }

    forward!(
        list_tools,
        dispatch_list_tools,
        ListToolsContext,
        neutral::ListParams,
        neutral::ListToolsResult
    );
    forward!(
        call_tool,
        dispatch_call_tool,
        CallToolContext,
        neutral::CallToolParams,
        neutral::CallToolResult
    );
    forward!(
        lookup_tool,
        dispatch_lookup_tool,
        ListToolsContext,
        String,
        Option<Arc<neutral::Tool>>
    );
    forward!(
        list_resources,
        dispatch_list_resources,
        ListResourcesContext,
        neutral::ListParams,
        neutral::ListResourcesResult
    );
    forward!(
        read_resource,
        dispatch_read_resource,
        ReadResourceContext,
        neutral::ReadResourceParams,
        neutral::ReadResourceResult
    );
    forward!(
        lookup_resource,
        dispatch_lookup_resource,
        ListResourcesContext,
        String,
        Option<neutral::Resource>
    );
    forward!(
        lookup_resource_template,
        dispatch_lookup_resource_template,
        ListResourceTemplatesContext,
        String,
        Option<neutral::ResourceTemplate>
    );
    forward!(
        list_resource_templates,
        dispatch_list_resource_templates,
        ListResourceTemplatesContext,
        neutral::ListParams,
        neutral::ListResourceTemplatesResult
    );
    forward!(
        list_prompts,
        dispatch_list_prompts,
        ListPromptsContext,
        neutral::ListParams,
        neutral::ListPromptsResult
    );
    forward!(
        get_prompt,
        dispatch_get_prompt,
        GetPromptContext,
        neutral::GetPromptParams,
        neutral::GetPromptResult
    );
    forward!(
        lookup_prompt,
        dispatch_lookup_prompt,
        ListPromptsContext,
        String,
        Option<neutral::Prompt>
    );
    forward!(
        complete,
        dispatch_complete,
        CompleteContext,
        neutral::CompleteParams,
        neutral::CompleteResult
    );
}

struct Mount {
    /// `None` for a flat mount, whose components keep their own names.
    prefix: Option<String>,
    /// Identifies this mount inside a pagination cursor. The prefix when there
    /// is one; otherwise `#{index}`, which cannot collide with a prefix because
    /// `#` is outside the prefix charset.
    cursor_id: String,
    /// The mounted server's own `server_info().name`, so a collision can name
    /// the servers involved. A flat mount has no prefix to blame.
    name: String,
    server: Box<dyn Mounted>,
}

impl Mount {
    /// How this mount is referred to in diagnostics.
    fn label(&self) -> &str {
        self.prefix.as_deref().unwrap_or(&self.name)
    }
}

// ---- the builder -------------------------------------------------------------

/// Assembles several servers into one. See [`CompositeServer`] for what a mount
/// does and does not bring with it.
pub struct Composite {
    info: Implementation,
    separator: String,
    instructions: Option<String>,
    versions: &'static [ProtocolVersion],
    mounts: Vec<Mount>,
}

impl std::fmt::Debug for Composite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Composite")
            .field("info", &self.info)
            .field("separator", &self.separator)
            .field("versions", &self.versions)
            .field("mounts", &Mounts(&self.mounts))
            .finish()
    }
}

/// How the mounts are labelled, for `Debug` — a mounted server is opaque.
/// A prefixed mount shows its prefix; a flat one shows its server's name in
/// braces, so the two cannot be confused.
struct Mounts<'a>(&'a [Mount]);

impl std::fmt::Debug for Mounts<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|m| match &m.prefix {
                Some(prefix) => prefix.clone(),
                None => format!("{{{}}}", m.name),
            }))
            .finish()
    }
}

impl Composite {
    /// The default separator between a mount's prefix and a component's own
    /// name.
    ///
    /// The spec's tool-name charset allows `.`, but the Anthropic and OpenAI
    /// APIs accept only `^[a-zA-Z0-9_-]{1,64}$`, so a host passing a dotted
    /// name straight through to a model API gets a `400`. `__` is what other
    /// aggregators settled on (Docker's MCP gateway moved to it from `:` for
    /// this reason; Envoy AI Gateway and MetaMCP use it too).
    pub const DEFAULT_SEPARATOR: &str = "__";

    /// Start an empty composite identified by `info`.
    #[must_use]
    pub fn new(info: Implementation) -> Self {
        Self {
            info,
            separator: Self::DEFAULT_SEPARATOR.to_owned(),
            instructions: None,
            versions: ProtocolVersion::SUPPORTED,
            mounts: Vec::new(),
        }
    }

    /// Join a prefixed mount's prefix and a component's name with `separator`
    /// instead of [`Composite::DEFAULT_SEPARATOR`] (`__`): `weather__forecast`.
    ///
    /// # Errors
    /// `separator` is empty or has a character outside the spec's tool-name
    /// set (`[A-Za-z0-9_.-]`), or a prefix already mounted would make the
    /// split ambiguous with it.
    pub fn with_separator(mut self, separator: impl Into<String>) -> McpResult<Self> {
        let separator = separator.into();
        if separator.is_empty()
            || !separator
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(McpError::invalid_params(format!(
                "the separator `{separator}` must be non-empty and use only tool-name \
                 characters: ASCII letters, digits, `_`, `-`, `.`"
            )));
        }
        for prefix in self.mounts.iter().filter_map(|m| m.prefix.as_deref()) {
            validate_prefix(prefix, &separator)?;
        }
        self.separator = separator;
        Ok(self)
    }

    /// Guidance returned to clients in discovery, describing the composed
    /// server as a whole. A mount's own instructions are not merged — they
    /// describe a server the client is not talking to.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Narrow the protocol revisions this composite accepts, as
    /// `#[server(protocols(…))]` does for a single server. Mounting a server
    /// that accepts fewer revisions than this set is an error.
    #[must_use]
    pub fn with_protocols(mut self, versions: &'static [ProtocolVersion]) -> Self {
        self.versions = versions;
        self
    }

    /// Mount `server` under `prefix`: its tools and prompts join this
    /// composite's as `{prefix}{separator}{name}` (`weather__forecast` by
    /// default), its resources and templates join under their own URIs.
    ///
    /// # Errors
    /// - `prefix` is empty, contains a character outside `[A-Za-z0-9_-]` (the
    ///   composed name has to remain a legal tool name everywhere), or would
    ///   make the split back to `(mount, name)` ambiguous: it contains the
    ///   separator, or ends so that the separator appears early (`a_` with
    ///   `__`).
    /// - `prefix` is already mounted.
    /// - `server` accepts fewer protocol revisions than this composite —
    ///   handlers are version-neutral, so a sub-server's pin cannot be honored
    ///   once mounted; narrow the composite with [`with_protocols`](Self::with_protocols).
    /// - `server`'s builder carries dispatcher-level configuration, which
    ///   belongs on the composite's own builder.
    pub fn mount<S>(self, prefix: impl AsRef<str>, server: ServerBuilder<S>) -> McpResult<Self>
    where
        S: McpServerCore,
    {
        let prefix = prefix.as_ref();
        validate_prefix(prefix, &self.separator)?;
        if self
            .mounts
            .iter()
            .any(|m| m.prefix.as_deref() == Some(prefix))
        {
            return Err(McpError::invalid_params(format!(
                "`{prefix}` is already mounted; give each mounted server a distinct prefix"
            )));
        }
        self.push(Some(prefix.to_owned()), server)
    }

    /// Mount `server` *without* a prefix: its tools and prompts join this
    /// composite under **their own names**, unchanged.
    ///
    /// This is how a public tool catalogue is assembled from several servers
    /// without renaming anything — a client's `read_note` stays `read_note`, so
    /// splitting one large server into focused ones is not a breaking change for
    /// anyone calling it. Prefixed [`mount`](Self::mount) remains the right
    /// choice for optional or third-party servers, where namespacing is a
    /// feature. The two compose freely in one composite.
    ///
    /// # Collisions
    ///
    /// Prefixing makes a name clash impossible; flat mounting does not, so it is
    /// **detected instead of prevented**. Two flat mounts exposing one tool name
    /// makes `tools/list` fail, naming both servers — no silent shadowing, since
    /// the spec gives a client no way to disambiguate two identical names.
    ///
    /// The check happens when the list is built, not at mount time, and that is
    /// deliberate: what a server exposes depends on the request. A tool gated by
    /// [`with_visibility`](crate::ServerBuilder::with_visibility) exists for one
    /// caller and not another, so a snapshot taken at mount time — with no
    /// identity — could report a clash no caller can reach, or miss one two
    /// privileged callers hit. [`preflight`](CompositeServer::preflight) runs
    /// the same check ahead of time for whichever identity you name.
    ///
    /// # Errors
    /// - `server` accepts fewer protocol revisions than this composite —
    ///   handlers are version-neutral, so a sub-server's pin cannot be honored
    ///   once mounted; narrow the composite with [`with_protocols`](Self::with_protocols).
    /// - `server`'s builder carries dispatcher-level configuration, which
    ///   belongs on the composite's own builder.
    pub fn mount_flat<S>(self, server: ServerBuilder<S>) -> McpResult<Self>
    where
        S: McpServerCore,
    {
        self.push(None, server)
    }

    /// The half of mounting that does not care whether there is a prefix.
    fn push<S>(mut self, prefix: Option<String>, server: ServerBuilder<S>) -> McpResult<Self>
    where
        S: McpServerCore,
    {
        let at = match &prefix {
            Some(prefix) => format!("mounted at `{prefix}`"),
            None => "mounted flat".to_owned(),
        };
        if let Some(setting) = server.dispatcher_setting() {
            return Err(McpError::invalid_params(format!(
                "the server {at} sets `{setting}`, which configures the dispatcher — there \
                 is one dispatcher and it is the composite's. Move the call to the \
                 composite's own builder."
            )));
        }
        let (server, router) = server.into_parts();
        let narrowed: Vec<&str> = self
            .versions
            .iter()
            .filter(|v| !server.supported_versions().contains(v))
            .map(ProtocolVersion::as_str)
            .collect();
        if !narrowed.is_empty() {
            return Err(McpError::invalid_params(format!(
                "the server {at} does not accept {narrowed:?}, which this composite does. \
                 Handlers are version-neutral, so mounting cannot honor a sub-server's pin \
                 — narrow the composite with `.protocols(…)` instead."
            )));
        }
        // A flat mount has no prefix to name it in a cursor, so it is identified
        // by its position. `#` is outside the prefix charset, so the two spaces
        // cannot overlap.
        let cursor_id = prefix
            .clone()
            .unwrap_or_else(|| format!("#{}", self.mounts.len()));
        let name = server.server_info().name;
        self.mounts.push(Mount {
            prefix,
            cursor_id,
            name,
            server: Box::new(Erased { server, router }),
        });
        Ok(self)
    }

    /// Freeze into the server value.
    #[must_use]
    pub fn build(self) -> CompositeServer {
        CompositeServer {
            inner: Arc::new(self),
            watches: Arc::default(),
            renamed: moka::sync::Cache::new(RENAMED_TOOLS),
        }
    }

    /// Freeze and begin building the dispatcher, registering exactly the
    /// capabilities the mounts between them provide — so an all-tools composite
    /// advertises `tools` and nothing else, just as a single server does.
    #[must_use]
    pub fn into_server(self) -> ServerBuilder<CompositeServer> {
        ServerBuilder::new(self.build())
    }
}

/// A mount prefix has to survive being concatenated into a tool name, and
/// split back out of one at the first `separator`.
fn validate_prefix(prefix: &str, separator: &str) -> McpResult<()> {
    if prefix.is_empty() {
        // An empty prefix would yield `__read_note`, which is neither flat nor
        // namespaced — so it names the method that actually means "flat".
        return Err(McpError::invalid_params(
            "a mount prefix may not be empty — use `mount_flat` to mount a server whose \
             tools and prompts keep their own names",
        ));
    }
    if let Some(bad) = prefix
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
    {
        return Err(McpError::invalid_params(format!(
            "the mount prefix `{prefix}` contains `{bad}` — a composed name must stay a \
             legal tool name: ASCII letters, digits, `_`, `-`"
        )));
    }
    // Names split at the first separator, so it has to fall right after the
    // prefix: not inside it, and not straddling its end (`a_` + `__`).
    if format!("{prefix}{separator}").find(separator) != Some(prefix.len()) {
        return Err(McpError::invalid_params(format!(
            "the mount prefix `{prefix}` would make `{prefix}{separator}name` split \
             ambiguously at `{separator}` — choose a prefix that neither contains the \
             separator nor ends with part of it"
        )));
    }
    Ok(())
}

// ---- the composed server -----------------------------------------------------

/// The server value a [`Composite`] freezes into. Implements every capability
/// trait by delegating to the mounts; which capabilities are *advertised* is
/// decided by [`McpServerCore::register`].
#[derive(Clone)]
pub struct CompositeServer {
    inner: Arc<Composite>,
    /// The mount (its index) each subscriber's watch of a URI went to, so
    /// its unwatch goes there too, whatever the mounts list by then.
    watches: Arc<parking_lot::Mutex<std::collections::HashMap<(Subscriber, String), usize>>>,
    /// Each prefixed tool as last renamed, by its composed name, with the
    /// mount's own definition it was renamed from. See [`Self::renamed`].
    renamed: moka::sync::Cache<String, Arc<RenamedTool>>,
}

/// A prefixed mount's tool under its composed name, and the mount's own
/// definition it was copied from, held weakly: while that is alive its
/// address can't be reused, so a pointer match means the same definition.
type RenamedTool = (std::sync::Weak<neutral::Tool>, Arc<neutral::Tool>);

/// How many renamed tools a composite keeps: as many as the dispatcher's
/// validator cache keeps compiled schemas, which they exist to hit.
const RENAMED_TOOLS: u64 = crate::catalog::DEFAULT_SCHEMA_CACHE;

impl std::fmt::Debug for CompositeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeServer")
            .field("info", &self.inner.info)
            .field("mounts", &Mounts(&self.inner.mounts))
            .finish()
    }
}

impl CompositeServer {
    /// Walk every list this composite serves, as `request` would see them, and
    /// report the first name or URI two mounts both claim.
    ///
    /// Flat mounts move collisions from impossible to *detected*, and detection
    /// happens when a list is built — which without this means the first real
    /// `tools/list` of a bad deploy is what surfaces the misconfiguration. Run
    /// this at startup and fail there instead.
    ///
    /// # What it can and cannot promise
    ///
    /// It checks the catalogue **as the identity in `request` sees it**. That is
    /// the honest limit: with
    /// [`with_visibility`](crate::ServerBuilder::with_visibility) installed, what
    /// a server exposes is a function of the caller, so no single check covers
    /// every caller. Pass a context per identity class that matters — an
    /// anonymous one, an admin one — rather than treating one pass as proof.
    ///
    /// Unlike a request, this drains every page, so a collision between mounts
    /// whose components land on different pages is caught too.
    ///
    /// # Errors
    /// The collision, naming both mounts and the identifier they share. Also any
    /// error a mount raises while listing, since a mount that cannot be listed
    /// cannot be checked.
    pub async fn preflight(&self, request: RequestContext) -> McpResult<()> {
        // A mount that keeps issuing cursors would otherwise hang startup. The
        // bound is far above any real catalogue, so tripping it means a mount is
        // misbehaving — which is itself worth failing on.
        const MAX_PAGES: usize = 1000;

        // Walks each mount to exhaustion and claims every composed identifier
        // into **one** map spanning all mounts and all pages.
        //
        // Going mount by mount rather than through the composite's own
        // `list_*` is what makes the cross-page promise real: a request's
        // `seen` map lives for one page, so two mounts whose components land on
        // different pages never met. It also keeps the owning mount in hand for
        // the error, which a composed page alone cannot say.
        macro_rules! drain {
            ($ctx:expr, $dispatch:ident, $field:ident, $kind:expr, $label:literal,
             |$mount:ident, $item:ident| $id:expr) => {{
                let ctx = $ctx;
                let mut seen: BTreeMap<String, String> = BTreeMap::new();
                for $mount in &self.inner.mounts {
                    let mut cursor: Option<String> = None;
                    let mut seen_cursors = std::collections::HashSet::new();
                    for page in 0.. {
                        if page == MAX_PAGES {
                            return Err(McpError::internal(format!(
                                "`{}` is still paginating {} after {MAX_PAGES} pages \
                                 — it is not terminating its cursor",
                                $mount.label(),
                                $label
                            )));
                        }
                        let mut params = neutral::ListParams::default();
                        params.cursor = cursor;
                        let Some(fut) = $mount.server.$dispatch(ctx.clone(), params) else {
                            break;
                        };
                        let result = fut.await?;
                        for $item in &result.$field {
                            claim(&mut seen, &$id, $mount, $kind)?;
                        }
                        match result.next_cursor {
                            Some(next) => {
                                if !seen_cursors.insert(next.clone()) {
                                    return Err(McpError::internal(format!(
                                        "`{}` repeated pagination cursor while listing {}",
                                        $mount.label(),
                                        $label
                                    )));
                                }
                                cursor = Some(next);
                            }
                            None => break,
                        }
                    }
                }
            }};
        }

        drain!(
            ListToolsContext::new(request.clone()),
            list_tools,
            tools,
            Kind::Tool,
            "tools",
            |mount, tool| match &mount.prefix {
                Some(prefix) => qualify(prefix, &self.inner.separator, &tool.name),
                None => tool.name.clone(),
            }
        );
        drain!(
            ListResourcesContext::new(request.clone()),
            list_resources,
            resources,
            Kind::Resource,
            "resources",
            // Resource URIs are never prefixed — a mount's URIs are its own.
            |mount, resource| resource.uri.clone()
        );
        drain!(
            ListResourceTemplatesContext::new(request.clone()),
            list_resource_templates,
            resource_templates,
            Kind::Template,
            "resource templates",
            |mount, template| template.uri_template.clone()
        );
        drain!(
            ListPromptsContext::new(request),
            list_prompts,
            prompts,
            Kind::Prompt,
            "prompts",
            |mount, prompt| match &mount.prefix {
                Some(prefix) => qualify(prefix, &self.inner.separator, &prompt.name),
                None => prompt.name.clone(),
            }
        );
        Ok(())
    }

    /// Split a *prefixed* name into the mount that owns it and the name it knows
    /// itself by. `None` when no mounted prefix claims it — which includes every
    /// name belonging to a flat mount.
    fn route(&self, qualified: &str) -> Option<(&Mount, String)> {
        let (prefix, name) = qualified.split_once(self.inner.separator.as_str())?;
        let mount = self
            .inner
            .mounts
            .iter()
            .find(|m| m.prefix.as_deref() == Some(prefix))?;
        Some((mount, name.to_owned()))
    }

    /// Resolve a caller-visible name to the mount serving it and the name that
    /// mount knows it by, for a call: a flat mount's exact name first, then
    /// the prefix split (the mount itself answers a name it doesn't serve).
    async fn resolve<'a, T, F>(
        &'a self,
        name: &str,
        lookup: F,
    ) -> McpResult<Option<(&'a Mount, String)>>
    where
        F: FnMut(&'a Mount, String) -> Option<BoxFuture<'static, McpResult<Option<T>>>>,
    {
        let (owner, failed) = self.flat_owner(name, lookup).await;
        if let Some((mount, _)) = owner? {
            return Ok(Some((mount, name.to_owned())));
        }
        match (self.route(name), failed) {
            (Some(routed), _) => Ok(Some(routed)),
            (None, Some(failed)) => Err(failed),
            (None, None) => Ok(None),
        }
    }

    /// The component a caller-visible name resolves to, as the dispatcher
    /// looks it up before a call: the flat mount exposing it, else the
    /// prefixed mount's own lookup, renamed to the name the caller used.
    async fn lookup<'a, T, F>(
        &'a self,
        name: String,
        mut lookup: F,
        rename: impl FnOnce(&mut T, String),
    ) -> McpResult<Option<T>>
    where
        F: FnMut(&'a Mount, String) -> Option<BoxFuture<'static, McpResult<Option<T>>>>,
    {
        let (owner, failed) = self.flat_owner(&name, &mut lookup).await;
        if let Some((_, found)) = owner? {
            return Ok(Some(found));
        }
        let Some((mount, own)) = self.route(&name) else {
            // The name may be the one flat mount that failed to answer's.
            return failed.map_or(Ok(None), Err);
        };
        let Some(fut) = lookup(mount, own) else {
            return Ok(None);
        };
        Ok(fut.await?.map(|mut found| {
            rename(&mut found, name);
            found
        }))
    }

    /// The flat mount exposing `name`, and the component it exposes, by
    /// asking each flat mount's own lookup.
    ///
    /// **A flat mount exposing the name exactly wins over splitting it at the
    /// first separator.** `#[tool(name = "git__status")]` is legal, and
    /// the split sent it to a mount prefixed `git` that had never heard of
    /// `status`, so a tool `tools/list` advertised could not be called.
    ///
    /// A flat mount's names are not derivable from the name itself, and they
    /// are not fixed either: visibility policies and dynamic catalogues both
    /// make the answer request-dependent. So each flat mount is asked for
    /// *this* request through its lookup, an indexed `match` for a
    /// `#[server]` and a list walk only for a server that doesn't override
    /// it. Every flat mount is asked, so two exposing one name is an error,
    /// not a first-wins. With no flat mount nothing is asked at all.
    ///
    /// The obvious alternative, dispatching to each mount until one does not
    /// answer "unknown tool", is **unsound**: a tool-level failure is a
    /// `CallToolResult` with `is_error`, indistinguishable from not knowing the
    /// name, so a call that genuinely ran and failed would be re-dispatched to
    /// the next server, running its side effects a second time.
    ///
    /// A flat mount whose lookup fails (an upstream that is down) is taken
    /// not to have the name, so it can't take every other mount's names
    /// down with it. Its failure comes back beside the answer, for the
    /// caller to report when no other mount has the name either.
    async fn flat_owner<'a, T, F>(
        &'a self,
        name: &str,
        mut lookup: F,
    ) -> (McpResult<Option<(&'a Mount, T)>>, Option<McpError>)
    where
        F: FnMut(&'a Mount, String) -> Option<BoxFuture<'static, McpResult<Option<T>>>>,
    {
        let mut owner = None;
        let mut failed = None;
        for mount in self.inner.mounts.iter().filter(|m| m.prefix.is_none()) {
            let Some(fut) = lookup(mount, name.to_owned()) else {
                continue;
            };
            match fut.await {
                Ok(Some(found)) => {
                    if owner.is_some() {
                        let ambiguous =
                            McpError::internal(format!("ambiguous flat component: {name}"));
                        return (Err(ambiguous), failed);
                    }
                    owner = Some((mount, found));
                }
                Ok(None) => {}
                Err(e) => {
                    unavailable(mount, &e);
                    failed.get_or_insert(e);
                }
            }
        }
        (Ok(owner), failed)
    }
}

/// Log a mount that failed to answer, which the composite then leaves out:
/// one unavailable mount (an upstream that is down) must not take every
/// other mount's components down with it.
fn unavailable(mount: &Mount, error: &McpError) {
    tracing::warn!(
        mount = %mount.label(),
        error = %error,
        "a mounted server failed to answer; serving the others"
    );
}

/// `{prefix}{separator}{name}`.
fn qualify(prefix: &str, separator: &str, name: &str) -> String {
    let mut out = String::with_capacity(prefix.len() + separator.len() + name.len());
    out.push_str(prefix);
    out.push_str(separator);
    out.push_str(name);
    out
}

/// Decode a cursor this composite minted into the index of the mount to resume
/// and the cursor *that mount* issued.
///
/// A cursor is opaque to the client but not to us: it has to say which mount is
/// mid-page, because a cursor only means something to the server that minted it.
/// Handing mount A's cursor to mount B — which is what forwarding the caller's
/// `cursor` to every mount would do — asks a server to interpret another
/// server's private state.
///
/// No cursor starts at the first mount. An unparseable one, or one naming a
/// mount that no longer exists, is a client error: cursors do not survive a
/// change to the composite's shape, and continuing from the beginning would
/// silently repeat a page the caller already has.
pub(crate) fn resume_at<'a>(
    cursor_ids: impl IntoIterator<Item = &'a str>,
    cursor: Option<&str>,
) -> McpResult<(usize, Option<String>)> {
    let Some(cursor) = cursor else {
        return Ok((0, None));
    };
    let bad = || {
        McpError::invalid_params(format!(
            "not a cursor this server issued: `{}`",
            turbomcp_core::budget::shortened(cursor, 120)
        ))
    };
    let (id, own) = cursor.split_once(CURSOR_SEP).ok_or_else(bad)?;
    let at = cursor_ids
        .into_iter()
        .position(|mount| mount == id)
        .ok_or_else(bad)?;
    // A cursor names a mount only when that mount reported another page, so
    // what follows the separator is the mount's own cursor, even when it's
    // empty: "an empty string is a valid cursor" (pagination, 2026-07-28).
    Ok((at, Some(own.to_owned())))
}

/// The cursor that resumes `mount` at its own cursor `own`.
///
/// It is not signed, and needs no secret: it can only name a mount and hand
/// that mount a string, which is what any client may send any server. Every
/// mount checks the cursors it is handed, and what a page returns is filtered
/// for the caller's visibility afterwards. So a cursor one replica issued
/// resumes on any other with the same mounts, and after a restart.
fn resume_cursor(mount: &Mount, own: &str) -> String {
    let mut cursor = String::with_capacity(mount.cursor_id.len() + 1 + own.len());
    cursor.push_str(&mount.cursor_id);
    cursor.push(CURSOR_SEP);
    cursor.push_str(own);
    cursor
}

/// The cache policy the dispatcher gives a list result whose handler set
/// none, after any clamp (a visibility policy makes it private). The
/// dispatcher puts it on the context of each list request, so a
/// [`CompositeServer`] can fold it in for a mount that left its page's
/// policy to the default.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ListCacheDefault(pub(crate) neutral::CachePolicy);

/// The cache policies of the pages one composed page is made of (SEP-2549).
///
/// A composed page may be cached only as its most restrictive part allows:
/// the shortest lifetime, and private if any part is. A mount that set no
/// policy is held to the default its page would have got on its own, so a
/// mount whose catalogue differs per caller can't be published for shared
/// caching on the strength of another mount's `public`. When no mount set
/// one, the page sets none either, and the dispatcher's default applies as
/// it would to any server's.
#[derive(Default)]
struct CacheFold {
    set: Option<neutral::CachePolicy>,
    unset: bool,
}

impl CacheFold {
    fn add(&mut self, policy: Option<neutral::CachePolicy>) {
        match policy {
            Some(policy) => self.set = Some(strictest(self.set, policy)),
            None => self.unset = true,
        }
    }

    fn finish(self, request: &RequestContext) -> Option<neutral::CachePolicy> {
        let set = self.set?;
        if !self.unset {
            return Some(set);
        }
        let default = request
            .extensions
            .get::<ListCacheDefault>()
            .map_or(neutral::CachePolicy::NO_CACHE, |d| d.0);
        Some(strictest(Some(set), default))
    }
}

/// The policy that allows no more than either of `a` and `b`.
fn strictest(a: Option<neutral::CachePolicy>, b: neutral::CachePolicy) -> neutral::CachePolicy {
    let Some(a) = a else { return b };
    let mut out = neutral::CachePolicy::NO_CACHE;
    out.ttl_ms = a.ttl_ms.min(b.ttl_ms);
    out.scope = if a.scope == neutral::CacheScope::Public && b.scope == neutral::CacheScope::Public
    {
        neutral::CacheScope::Public
    } else {
        neutral::CacheScope::Private
    };
    out
}

/// One page of a composed list.
///
/// Walks the mounts from wherever `params.cursor` left off, handing the
/// resuming mount its own cursor and every later mount none, and **stops at the
/// first mount that reports another page** — returning a cursor that names it.
/// That is what keeps a mount's `next_cursor` from being dropped: the page ends
/// where the pagination does, rather than concatenating first pages and
/// discarding the rest.
///
/// A mount whose list fails is left out of the page (logged), so one
/// unavailable mount doesn't fail the whole catalogue; the failure is the
/// caller's only when no mount answered, or when it is the mount the caller's
/// cursor resumes, whose cursor may be what it refused.
///
/// `$adapt` runs per item with the owning mount in scope, and may borrow
/// anything the caller declared before the invocation (the duplicate-URI set,
/// for the two resource lists).
macro_rules! page_through {
    ($self:ident, $ctx:ident, $params:ident, $dispatch:ident, $field:ident, $result:ty,
     |$mount:ident, $item:ident| $adapt:block) => {{
        let mounts = &$self.inner.mounts;
        let (start, mut own) = resume_at(
            mounts.iter().map(|m| m.cursor_id.as_str()),
            $params.cursor.as_deref(),
        )?;
        let mut items = Vec::new();
        let mut next = None;
        let mut meta = serde_json::Map::new();
        let mut extra = serde_json::Map::new();
        let mut cache = CacheFold::default();
        let (mut answered, mut failed) = (false, None);
        for $mount in &mounts[start..] {
            let mut params = $params.clone();
            // Only the mount the cursor names gets one; the rest start fresh.
            params.cursor = own.take();
            let resuming = params.cursor.is_some();
            let Some(fut) = $mount.server.$dispatch($ctx.clone(), params) else {
                continue;
            };
            let page = match fut.await {
                Ok(page) => page,
                Err(e) if resuming => return Err(e),
                Err(e) => {
                    unavailable($mount, &e);
                    failed.get_or_insert(e);
                    continue;
                }
            };
            answered = true;
            cache.add(page.cache);
            for (k, v) in page.meta {
                meta.entry(k).or_insert(v);
            }
            for (k, v) in page.extra {
                extra.entry(k).or_insert(v);
            }
            #[allow(unused_mut)]
            for mut $item in page.$field {
                $adapt
                items.push($item);
            }
            if let Some(cursor) = page.next_cursor {
                next = Some(resume_cursor($mount, &cursor));
                break;
            }
        }
        if let (false, Some(failed)) = (answered, failed) {
            return Err(failed);
        }
        let mut out = <$result>::new(items);
        out.next_cursor = next;
        out.meta = meta;
        out.extra = extra;
        out.cache = cache.finish(&$ctx.base);
        Ok(out)
    }};
}

impl McpServerCore for CompositeServer {
    fn server_info(&self) -> Implementation {
        self.inner.info.clone()
    }

    fn supported_versions(&self) -> &'static [ProtocolVersion] {
        self.inner.versions
    }

    fn instructions(&self) -> Option<String> {
        self.inner.instructions.clone()
    }

    fn register(&self, mut router: MethodRouter<Self>) -> MethodRouter<Self> {
        let (mut tools, mut resources, mut prompts, mut completions, mut logging) =
            (false, false, false, false, false);
        for mount in &self.inner.mounts {
            let s = mount.server.as_ref();
            tools |= s.has_tools();
            resources |= s.has_resources();
            prompts |= s.has_prompts();
            completions |= s.has_completions();
            logging |= s.has_logging();
        }
        if tools {
            router = router.with_tools();
        }
        if resources {
            router = router.with_resources();
        }
        if prompts {
            router = router.with_prompts();
        }
        if completions {
            router = router.with_completions();
        }
        if logging {
            router = router.with_logging();
        }
        router
    }

    async fn on_initialize(&self, ctx: &crate::InitializeContext) -> McpResult<()> {
        for mount in &self.inner.mounts {
            mount.server.on_initialize(ctx.clone()).await?;
        }
        Ok(())
    }

    fn on_cancelled(
        &self,
        ctx: &crate::CancelledContext,
        request_id: &turbomcp_core::RequestId,
        reason: Option<&str>,
    ) {
        for mount in &self.inner.mounts {
            mount.server.on_cancelled(ctx, request_id, reason);
        }
    }
}

impl CompositeServer {
    /// Whether any mount's capabilities say `flag`.
    fn any_flag(&self, flag: impl Fn(crate::router::CapabilityFlags) -> bool) -> bool {
        self.inner
            .mounts
            .iter()
            .any(|m| flag(m.server.capability_flags()))
    }

    /// Start watching `uri` on the mount that serves it, found as a read of
    /// it would find it, on behalf of the request that subscribed.
    ///
    /// URIs aren't prefixed, so the mount isn't in the URI; telling every
    /// mount instead disclosed each subscribed URI, and who subscribed, to
    /// mounts that don't serve it (a third party's upstream, one the
    /// subscriber can't see). A URI no mount declares (lists, or matches a
    /// template of) goes nowhere: a mount that serves URIs it doesn't list
    /// declares them through its
    /// [`lookup_resource`](WithResources::lookup_resource), which is what a
    /// visibility policy needs of it too.
    async fn watch_owner(&self, ctx: &WatchContext, uri: String) {
        let owner = match self.resource_owner(&ctx.base, &uri).await {
            Ok(Some((mount, _))) => mount,
            Ok(None) => {
                tracing::debug!(uri = %uri, "no mounted server declares a watched URI");
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not find the mount serving a watched URI");
                return;
            }
        };
        let index = self
            .inner
            .mounts
            .iter()
            .position(|m| std::ptr::eq(m, owner))
            .expect("the owner is one of the mounts");
        self.watches
            .lock()
            .insert((ctx.subscriber.clone(), uri.clone()), index);
        if let Some(hook) = owner
            .server
            .watch(WatchEvent::Start(Box::new(ctx.clone()), uri))
        {
            hook.await;
        }
    }

    /// Stop the watch [`watch_owner`](Self::watch_owner) started, on the
    /// mount it started on.
    async fn unwatch_owner(&self, subscriber: &Subscriber, uri: String) {
        let index = self
            .watches
            .lock()
            .remove(&(subscriber.clone(), uri.clone()));
        let Some(mount) = index.and_then(|i| self.inner.mounts.get(i)) else {
            return;
        };
        if let Some(hook) = mount
            .server
            .watch(WatchEvent::Stop(subscriber.clone(), uri))
        {
            hook.await;
        }
    }
}

impl CompositeServer {
    /// `tool`, a prefixed mount's own definition, under its composed `name`:
    /// the copy made the last time, while the mount still hands out the same
    /// definition. Each call through a prefixed mount used to make a fresh
    /// copy, which missed the dispatcher's validator cache (keyed by the
    /// tool's `Arc`) and had it find the compiled schema by hashing the
    /// whole schema instead.
    fn renamed(&self, tool: &Arc<neutral::Tool>, name: String) -> Arc<neutral::Tool> {
        if let Some(kept) = self.renamed.get(&name)
            && kept.0.upgrade().is_some_and(|own| Arc::ptr_eq(&own, tool))
        {
            return Arc::clone(&kept.1);
        }
        let mut copy = neutral::Tool::clone(tool);
        copy.name.clone_from(&name);
        let copy = Arc::new(copy);
        self.renamed
            .insert(name, Arc::new((Arc::downgrade(tool), Arc::clone(&copy))));
        copy
    }
}

impl WithTools for CompositeServer {
    fn tools_list_changed(&self) -> bool {
        self.any_flag(|f| f.tools_list_changed)
    }

    /// Routed, not listed: the flat mounts' own lookups, else the prefixed
    /// mount's. Every `tools/call` looks its tool up first, so a list walk
    /// here would cost each call the whole composed catalogue.
    async fn lookup_tool(
        &self,
        ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<Arc<neutral::Tool>>> {
        // A flat mount's tool comes back as its server shared it; only a
        // prefixed one is renamed, and so copied.
        self.lookup(
            name,
            |mount, name| mount.server.lookup_tool(ctx.clone(), name),
            |tool, name| *tool = self.renamed(tool, name),
        )
        .await
    }

    async fn list_tools(
        &self,
        ctx: &ListToolsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        page_through!(
            self,
            ctx,
            params,
            list_tools,
            tools,
            neutral::ListToolsResult,
            |mount, tool| {
                if let Some(prefix) = &mount.prefix {
                    tool.name = qualify(prefix, &self.inner.separator, &tool.name);
                    if tool.name.len() > MODEL_API_TOOL_NAME {
                        tracing::warn!(
                            tool = %tool.name,
                            "a mounted tool's name is over {MODEL_API_TOOL_NAME} characters; \
                             the Anthropic and OpenAI APIs reject it (use a shorter prefix)"
                        );
                    }
                }
                // The spec bounds a tool name at 128 characters and clients
                // reject or mangle what exceeds it. The macro checks a name it
                // generates, but the composed name only exists here — and a flat
                // mount may be a server this process never declared.
                if tool.name.len() > MAX_TOOL_NAME {
                    return Err(McpError::internal(format!(
                        "the tool `{}` from `{}` is {} characters, over the spec's \
                         {MAX_TOOL_NAME}-character limit{}",
                        tool.name,
                        mount.label(),
                        tool.name.len(),
                        if mount.prefix.is_some() {
                            " once mounted — use a shorter prefix"
                        } else {
                            ""
                        },
                    )));
                }
                claim(&mut seen, &tool.name, mount, Kind::Tool)?;
            }
        )
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        mut params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        // A name a flat mount exposes verbatim only that mount can confirm.
        let routed = self
            .resolve(&params.name, |mount, name| {
                mount
                    .server
                    .lookup_tool(ListToolsContext::new(ctx.base.clone()), name)
            })
            .await?;
        let Some((mount, name)) = routed else {
            // Unreachable in practice: the dispatcher's `prepare_tool` refuses
            // an unlisted name with the spec's `-32602` before reaching here.
            // Kept as the honest answer for a direct caller.
            return Err(McpError::invalid_params(format!(
                "unknown tool: {}",
                params.name
            )));
        };
        params.name = name;
        let Some(fut) = mount.server.call_tool(ctx.clone(), params) else {
            return Ok(neutral::CallToolResult::error(format!(
                "the server mounted at `{}` serves no tools",
                mount.label()
            )));
        };
        fut.await
    }
}

/// What a mount's lookup found for a URI.
enum Owned {
    Resource(neutral::Resource),
    Template(neutral::ResourceTemplate),
}

impl CompositeServer {
    /// The mount that owns `uri`, and the component that makes it the owner:
    /// the first mount that lists it exactly, or else the first whose template
    /// matches it. Exact listings outrank templates across mounts, in the
    /// order the dispatcher's visibility check asks (resource, then template).
    ///
    /// A mount whose lookup fails (an upstream that is down) is passed over,
    /// so it can't fail the reads of every mount after it. Its failure is
    /// the answer only when no mount owns the URI, which it may have.
    async fn resource_owner(
        &self,
        base: &RequestContext,
        uri: &str,
    ) -> McpResult<Option<(&Mount, Owned)>> {
        let mut failed = None;
        for mount in &self.inner.mounts {
            let Some(fut) = mount
                .server
                .lookup_resource(ListResourcesContext::new(base.clone()), uri.to_owned())
            else {
                continue;
            };
            match fut.await {
                Ok(Some(resource)) => return Ok(Some((mount, Owned::Resource(resource)))),
                Ok(None) => {}
                Err(e) => {
                    unavailable(mount, &e);
                    failed.get_or_insert(e);
                }
            }
        }
        for mount in &self.inner.mounts {
            let Some(fut) = mount.server.lookup_resource_template(
                ListResourceTemplatesContext::new(base.clone()),
                uri.to_owned(),
            ) else {
                continue;
            };
            match fut.await {
                Ok(Some(template)) => return Ok(Some((mount, Owned::Template(template)))),
                Ok(None) => {}
                Err(e) => {
                    unavailable(mount, &e);
                    failed.get_or_insert(e);
                }
            }
        }
        failed.map_or(Ok(None), Err)
    }
}

impl CompositeServer {
    /// The mount that declares what a `ref/resource` completion names: the
    /// first that lists `uri` as a resource, else the first that lists a
    /// template whose `uriTemplate` is `uri` exactly. The same order, and
    /// the same exact match, as the dispatcher's check of the reference.
    ///
    /// Not [`resource_owner`](Self::resource_owner): that matches `uri` as a
    /// concrete URI against each mount's templates, and a template's text
    /// can match another mount's pattern (`files://{+p}` matches the string
    /// `files://{path}{?rev}`).
    async fn reference_owner(&self, base: &RequestContext, uri: &str) -> McpResult<Option<&Mount>> {
        let mut failed = None;
        for mount in &self.inner.mounts {
            let Some(fut) = mount
                .server
                .lookup_resource(ListResourcesContext::new(base.clone()), uri.to_owned())
            else {
                continue;
            };
            match fut.await {
                Ok(Some(_)) => return Ok(Some(mount)),
                Ok(None) => {}
                Err(e) => {
                    unavailable(mount, &e);
                    failed.get_or_insert(e);
                }
            }
        }
        for mount in &self.inner.mounts {
            let found = crate::catalog::find(
                |params| {
                    let listed = mount.server.list_resource_templates(
                        ListResourceTemplatesContext::new(base.clone()),
                        params,
                    );
                    async move {
                        let Some(listed) = listed else {
                            return Ok((Vec::new(), None));
                        };
                        let page = listed.await?;
                        Ok((page.resource_templates, page.next_cursor))
                    }
                },
                |t: &neutral::ResourceTemplate| t.uri_template == uri,
            )
            .await;
            match found {
                Ok(Some(_)) => return Ok(Some(mount)),
                Ok(None) => {}
                Err(e) => {
                    unavailable(mount, &e);
                    failed.get_or_insert(e);
                }
            }
        }
        failed.map_or(Ok(None), Err)
    }
}

impl WithResources for CompositeServer {
    fn resources_list_changed(&self) -> bool {
        self.any_flag(|f| f.resources_list_changed)
    }

    fn resources_subscribe(&self) -> bool {
        self.any_flag(|f| f.resources_subscribe)
    }

    async fn watch_resource(&self, ctx: &WatchContext, uri: String) {
        self.watch_owner(ctx, uri).await;
    }

    async fn unwatch_resource(&self, subscriber: &Subscriber, uri: String) {
        self.unwatch_owner(subscriber, uri).await;
    }

    async fn list_resources(
        &self,
        ctx: &ListResourcesContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        page_through!(
            self,
            ctx,
            params,
            list_resources,
            resources,
            neutral::ListResourcesResult,
            |mount, resource| {
                claim(&mut seen, &resource.uri, mount, Kind::Resource)?;
            }
        )
    }

    async fn list_resource_templates(
        &self,
        ctx: &ListResourceTemplatesContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourceTemplatesResult> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        page_through!(
            self,
            ctx,
            params,
            list_resource_templates,
            resource_templates,
            neutral::ListResourceTemplatesResult,
            |mount, template| {
                claim(&mut seen, &template.uri_template, mount, Kind::Template)?;
            }
        )
    }

    /// The first mount's own lookup that finds `uri` listed. A mount's
    /// overridden lookup (a dynamic catalogue) is asked, not just its list.
    async fn lookup_resource(
        &self,
        ctx: &ListResourcesContext,
        uri: String,
    ) -> McpResult<Option<neutral::Resource>> {
        Ok(self
            .resource_owner(&ctx.base, &uri)
            .await?
            .and_then(|(_, owned)| match owned {
                Owned::Resource(resource) => Some(resource),
                Owned::Template(_) => None,
            }))
    }

    /// The first mount's template matching `uri`, when no mount lists it.
    async fn lookup_resource_template(
        &self,
        ctx: &ListResourceTemplatesContext,
        uri: String,
    ) -> McpResult<Option<neutral::ResourceTemplate>> {
        Ok(self
            .resource_owner(&ctx.base, &uri)
            .await?
            .and_then(|(_, owned)| match owned {
                Owned::Template(template) => Some(template),
                Owned::Resource(_) => None,
            }))
    }

    async fn read_resource(
        &self,
        ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        // URIs are not prefixed, so the owning mount can't be derived from the
        // URI. The owner is the mount whose own lookup declares it, found the
        // same way the lookups above find the component a visibility policy
        // judges, so the read goes to the server that component belongs to.
        // Trying each mount until one didn't answer "not found" let a policy
        // pass one mount's visible `note://{id}` and a second mount's hidden,
        // overlapping `note://{+path}` serve the read.
        if let Some((mount, _)) = self.resource_owner(&ctx.base, &params.uri).await? {
            let Some(fut) = mount.server.read_resource(ctx.clone(), params.clone()) else {
                return Err(McpError::resource_not_found(params.uri));
            };
            return fut.await;
        }
        // No mount declares it. Under a visibility policy the dispatcher
        // refused it already (a URI the policy can't judge is hidden); with no
        // policy the handlers decide, as a single server's would, so ask each
        // in turn. Only "not found" falls through: a mount that serves the URI
        // and failed for its own reasons must report that, not be retried
        // against one that doesn't.
        for mount in &self.inner.mounts {
            let Some(fut) = mount.server.read_resource(ctx.clone(), params.clone()) else {
                continue;
            };
            match fut.await {
                Err(e) if matches!(e.kind(), McpErrorKind::ResourceNotFound(_)) => continue,
                other => return other,
            }
        }
        Err(McpError::resource_not_found(params.uri))
    }
}

impl WithPrompts for CompositeServer {
    fn prompts_list_changed(&self) -> bool {
        self.any_flag(|f| f.prompts_list_changed)
    }

    /// Routed like [`lookup_tool`](WithTools::lookup_tool).
    async fn lookup_prompt(
        &self,
        ctx: &ListPromptsContext,
        name: String,
    ) -> McpResult<Option<neutral::Prompt>> {
        self.lookup(
            name,
            |mount, name| mount.server.lookup_prompt(ctx.clone(), name),
            |prompt, name| prompt.name = name,
        )
        .await
    }

    async fn list_prompts(
        &self,
        ctx: &ListPromptsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        page_through!(
            self,
            ctx,
            params,
            list_prompts,
            prompts,
            neutral::ListPromptsResult,
            |mount, prompt| {
                if let Some(prefix) = &mount.prefix {
                    prompt.name = qualify(prefix, &self.inner.separator, &prompt.name);
                }
                claim(&mut seen, &prompt.name, mount, Kind::Prompt)?;
            }
        )
    }

    async fn get_prompt(
        &self,
        ctx: &GetPromptContext,
        mut params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        let routed = self
            .resolve(&params.name, |mount, name| {
                mount
                    .server
                    .lookup_prompt(ListPromptsContext::new(ctx.base.clone()), name)
            })
            .await?;
        let Some((mount, name)) = routed else {
            return Err(McpError::invalid_params(format!(
                "unknown prompt: {}",
                params.name
            )));
        };
        params.name = name;
        let Some(fut) = mount.server.get_prompt(ctx.clone(), params) else {
            return Err(McpError::invalid_params(format!(
                "the server mounted at `{}` serves no prompts",
                mount.label()
            )));
        };
        fut.await
    }
}

impl WithCompletions for CompositeServer {
    async fn complete(
        &self,
        ctx: &CompleteContext,
        mut params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        match &mut params.reference {
            // A prompt reference names a prompt. A prefixed one routes exactly;
            // an unprefixed one is resolved the same way `get_prompt` resolves
            // it, so completion and the call it completes for agree on the owner.
            neutral::CompletionReference::Prompt { name, .. } => {
                let routed = self
                    .resolve(name, |mount, name| {
                        mount
                            .server
                            .lookup_prompt(ListPromptsContext::new(ctx.base.clone()), name)
                    })
                    .await?;
                let Some((mount, own)) = routed else {
                    return Ok(neutral::CompleteResult::new(vec![]));
                };
                *name = own;
                match mount.server.complete(ctx.clone(), params) {
                    Some(fut) => fut.await,
                    None => Ok(neutral::CompleteResult::new(vec![])),
                }
            }
            // A resource reference names a listed resource's URI or a
            // template's exact `uriTemplate`, which aren't prefixed. It goes
            // to the mount that declares it, found as the dispatcher found it
            // when it judged the reference, and to no other: a mount that
            // doesn't declare the template has no business answering for it,
            // and may be one the caller can't see.
            neutral::CompletionReference::ResourceTemplate { uri, .. } => {
                let uri = uri.clone();
                let Some(mount) = self.reference_owner(&ctx.base, &uri).await? else {
                    return Ok(neutral::CompleteResult::new(vec![]));
                };
                match mount.server.complete(ctx.clone(), params) {
                    Some(fut) => fut.await,
                    None => Ok(neutral::CompleteResult::new(vec![])),
                }
            }
            // `CompletionReference` is `#[non_exhaustive]`. A kind added later
            // has no routing rule here yet, and an empty completion is always a
            // legal reply — better than guessing a mount.
            _ => Ok(neutral::CompleteResult::new(vec![])),
        }
    }
}

/// What sort of thing a wire-visible identifier names, so a collision can say
/// what to do about it.
#[derive(Clone, Copy)]
enum Kind {
    Tool,
    Prompt,
    Resource,
    Template,
}

impl Kind {
    fn what(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Prompt => "prompt",
            Self::Resource => "resource URI",
            Self::Template => "template URI",
        }
    }

    /// The fix, which differs by why the identifier is unprefixed.
    fn remedy(self) -> &'static str {
        match self {
            // Names are prefixed unless a mount is flat, so a clash means two
            // flat mounts — or a flat one against a prefixed one's product.
            Self::Tool | Self::Prompt => {
                "flat mounts do not rename, so two of them cannot expose the same name — \
                 mount one under a prefix instead"
            }
            Self::Resource | Self::Template => {
                "resource URIs are never prefixed by mounting — give each server its own \
                 scheme or authority"
            }
        }
    }
}

/// Record `id` as claimed by `mount`, refusing a second claim.
///
/// Two mounts exposing one wire-visible identifier is a genuine ambiguity:
/// nothing in the request says which was meant, and letting the first win would
/// silently hide the second — which the spec gives a client no way to detect.
/// The `#[server]` macro rejects the same collision within one server at compile
/// time; across mounts it can only be seen here.
///
/// On a *request* the check is per page, which is everything a mount has unless
/// it paginates: catching a collision between two mounts whose components land
/// on different pages would mean draining every mount on every request, which
/// is the cost pagination exists to avoid.
/// [`CompositeServer::preflight`] drains, and so catches those too.
fn claim(
    seen: &mut BTreeMap<String, String>,
    id: &str,
    mount: &Mount,
    kind: Kind,
) -> McpResult<()> {
    if let Some(first) = seen.insert(id.to_owned(), mount.label().to_owned()) {
        return Err(McpError::internal(format!(
            "two mounted servers expose the {} `{id}`: `{first}` and `{}` — {}",
            kind.what(),
            mount.label(),
            kind.remedy(),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IntoServerBuilder;

    /// "An empty string is a valid cursor": a mount that pages with `""` is
    /// resumed with it, not restarted from its first page.
    #[test]
    fn a_mounts_empty_cursor_resumes_it() {
        assert_eq!(
            resume_at(["a", "b"], Some("b:")).unwrap(),
            (1, Some(String::new()))
        );
        assert_eq!(
            resume_at(["a", "b"], Some("a:x")).unwrap(),
            (0, Some("x".into()))
        );
        assert_eq!(resume_at(["a", "b"], None).unwrap(), (0, None));
        assert!(resume_at(["a", "b"], Some("c:x")).is_err());
    }

    #[derive(Clone)]
    struct Bare;

    impl McpServerCore for Bare {
        fn server_info(&self) -> Implementation {
            Implementation::new("bare", "1.0.0")
        }
    }

    #[derive(Clone)]
    struct Pinned;

    impl McpServerCore for Pinned {
        fn server_info(&self) -> Implementation {
            Implementation::new("pinned", "1.0.0")
        }
        fn supported_versions(&self) -> &'static [ProtocolVersion] {
            &[ProtocolVersion::V2025_11_25]
        }
    }

    fn composite() -> Composite {
        Composite::new(Implementation::new("gateway", "1.0.0"))
    }

    #[test]
    fn a_prefix_must_survive_being_part_of_a_tool_name() {
        for bad in ["", "we.ather", "we ather", "wéather", "weather/x"] {
            let err = composite()
                .mount(bad, Bare.into_server())
                .expect_err("`{bad}` should be rejected");
            assert!(
                err.to_string().contains("prefix"),
                "unhelpful message for `{bad}`: {err}"
            );
        }
        for good in ["weather", "weather-api", "weather_api", "v2"] {
            composite()
                .mount(good, Bare.into_server())
                .unwrap_or_else(|e| panic!("`{good}` should be accepted: {e}"));
        }
    }

    /// Names split at the first separator, so a prefix can't contain it or
    /// end with part of it: `a_` + `__` + `x` is `a___x`, which splits to
    /// `a` and `_x`.
    #[test]
    fn a_prefix_that_would_split_early_is_refused() {
        for bad in ["we__ather", "weather_", "a_"] {
            let err = composite()
                .mount(bad, Bare.into_server())
                .expect_err("`{bad}` should be rejected");
            assert!(err.to_string().contains("ambiguous"), "{bad}: {err}");
        }
        composite()
            .mount("_weather", Bare.into_server())
            .expect("a leading underscore splits fine");
    }

    #[test]
    fn the_separator_is_configurable_and_checked() {
        let dotted = composite().with_separator(".").unwrap();
        dotted
            .mount("weather", Bare.into_server())
            .expect("a prefix without the separator");
        assert!(composite().with_separator("").is_err());
        assert!(composite().with_separator("/").is_err());
        // Changing it re-checks what is already mounted.
        let err = composite()
            .mount("we-ather", Bare.into_server())
            .unwrap()
            .with_separator("-")
            .expect_err("`we-ather` contains the new separator");
        assert!(err.to_string().contains("ambiguous"), "{err}");
    }

    #[test]
    fn a_prefix_may_be_used_once() {
        let err = composite()
            .mount("weather", Bare.into_server())
            .unwrap()
            .mount("weather", Bare.into_server())
            .expect_err("the second mount should be rejected");
        assert!(err.to_string().contains("already mounted"), "{err}");
    }

    #[test]
    fn a_mount_may_not_be_narrower_than_the_composite() {
        // Mounting a pinned server under a full-range composite would silently
        // serve it revisions its author excluded.
        let err = composite()
            .mount("pinned", Pinned.into_server())
            .expect_err("a narrower mount should be rejected");
        assert!(err.to_string().contains("2025-06-18"), "{err}");
        assert!(err.to_string().contains(".protocols("), "{err}");

        // …and narrowing the composite to match is the fix the message names.
        composite()
            .with_protocols(&[ProtocolVersion::V2025_11_25])
            .mount("pinned", Pinned.into_server())
            .expect("a matching composite should accept it");
    }

    #[test]
    fn dispatcher_settings_on_a_mount_are_refused_not_ignored() {
        let err = composite()
            .mount("weather", Bare.into_server().with_tasks())
            .expect_err("a dispatcher-level setting should be rejected");
        assert!(err.to_string().contains("with_tasks"), "{err}");
        assert!(err.to_string().contains("dispatcher"), "{err}");
    }
}
