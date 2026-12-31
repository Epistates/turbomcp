//! [`MethodRouter`]: the capability registry that backs a [`VersionDispatcher`].
//!
//! The router stores one type-erased handler closure per supported method.
//! Registration methods (`with_tools`, `with_resources`, …) are bounded on the
//! corresponding capability trait, so a server can only register `tools/*` if it
//! actually implements [`WithTools`] — yet the *dispatcher* needs only
//! [`McpServerCore`], because the trait bound is erased into the stored closure
//! (axum's pattern).
//!
//! Two consequences fall out for free:
//! - Advertised capabilities are derived from what's registered ([`has_tools`]
//!   et al.), so they cannot drift from the handlers.
//! - `#[server]` registers exactly the capabilities the user implemented,
//!   with no per-server boilerplate here.
//!
//! Every handler closure has the same shape — `Fn(S, Ctx, Params) -> BoxFuture`
//! — so the slot type aliases and dispatch methods are generated from two small
//! macros to keep them in lockstep.
//!
//! [`VersionDispatcher`]: crate::VersionDispatcher
//! [`has_tools`]: MethodRouter::has_tools

use std::sync::Arc;

use futures::future::BoxFuture;

use turbomcp_core::{McpError, McpErrorKind, McpResult};
use turbomcp_protocol::neutral;

use crate::context::{
    CallToolContext, CompleteContext, GetPromptContext, ListPromptsContext,
    ListResourceTemplatesContext, ListResourcesContext, ListToolsContext, ReadResourceContext,
};
use crate::intercept::{Interceptor, hooks};
use crate::subscriptions::WatchEvent;
use crate::tool_transform::ToolTransform;
use crate::traits::{McpServerCore, WithCompletions, WithPrompts, WithResources, WithTools};

/// Convert a `ToolExecutionFailed` error into a `CallToolResult { is_error: true }`,
/// leaving protocol errors and `Ok` results untouched.
pub(crate) fn normalize_tool_execution_failed(
    result: McpResult<neutral::CallToolResult>,
) -> McpResult<neutral::CallToolResult> {
    match result {
        Err(e) if matches!(e.kind(), McpErrorKind::ToolExecutionFailed { .. }) => {
            Ok(crate::response::tool_error(&e, e.to_string()))
        }
        other => other,
    }
}

/// The answer to a call whose caller lacks `scopes`: a tool error the model
/// can read, and, where the transport can send one (HTTP with an
/// authenticator), the step-up challenge naming them.
pub(crate) fn scope_refusal(
    challenge: Option<&turbomcp_service::ScopeChallenge>,
    scopes: Vec<String>,
) -> neutral::CallToolResult {
    if let Some(challenge) = challenge {
        challenge.demand(&scopes);
    }
    neutral::CallToolResult::from_error(&McpError::insufficient_scope(scopes))
}

/// Where this request's step-up challenge goes, when its transport takes one.
fn scope_challenge(
    ctx: &turbomcp_core::RequestContext,
) -> Option<turbomcp_service::ScopeChallenge> {
    ctx.extensions
        .get::<turbomcp_service::ScopeChallenge>()
        .cloned()
}

/// `op`, filling `challenge` with the scopes an
/// [`InsufficientScope`](McpErrorKind::InsufficientScope) it fails with names,
/// so the HTTP transport answers with the step-up challenge.
fn challenging<R: Send + 'static>(
    challenge: Option<turbomcp_service::ScopeChallenge>,
    op: BoxFuture<'static, McpResult<R>>,
) -> BoxFuture<'static, McpResult<R>> {
    let Some(challenge) = challenge else {
        return op;
    };
    Box::pin(async move {
        let out = op.await;
        if let Err(e) = &out
            && let McpErrorKind::InsufficientScope(scopes) = e.kind()
        {
            challenge.demand(scopes);
        }
        out
    })
}

/// A type-erased `Fn(S, Ctx, Params) -> BoxFuture<Result>` handler.
type Slot<S, C, P, R> = Arc<dyn Fn(S, C, P) -> BoxFuture<'static, McpResult<R>> + Send + Sync>;

/// Type alias for one operation's [`Slot`].
macro_rules! handler_slot {
    ($alias:ident<$s:ident>, $ctx:ty, $params:ty, $result:ty) => {
        type $alias<$s> = Slot<$s, $ctx, $params, $result>;
    };
}

handler_slot!(
    ListToolsHandler<S>,
    ListToolsContext,
    neutral::ListParams,
    neutral::ListToolsResult
);
handler_slot!(
    CallToolHandler<S>,
    CallToolContext,
    neutral::CallToolParams,
    neutral::CallToolResult
);
handler_slot!(
    ListResourcesHandler<S>,
    ListResourcesContext,
    neutral::ListParams,
    neutral::ListResourcesResult
);
handler_slot!(
    ReadResourceHandler<S>,
    ReadResourceContext,
    neutral::ReadResourceParams,
    neutral::ReadResourceResult
);
handler_slot!(
    ListResourceTemplatesHandler<S>,
    ListResourceTemplatesContext,
    neutral::ListParams,
    neutral::ListResourceTemplatesResult
);
handler_slot!(
    ListPromptsHandler<S>,
    ListPromptsContext,
    neutral::ListParams,
    neutral::ListPromptsResult
);
handler_slot!(
    GetPromptHandler<S>,
    GetPromptContext,
    neutral::GetPromptParams,
    neutral::GetPromptResult
);
handler_slot!(
    CompleteHandler<S>,
    CompleteContext,
    neutral::CompleteParams,
    neutral::CompleteResult
);

handler_slot!(
    LookupToolHandler<S>,
    ListToolsContext,
    String,
    Option<Arc<neutral::Tool>>
);

handler_slot!(
    LookupPromptHandler<S>,
    ListPromptsContext,
    String,
    Option<neutral::Prompt>
);

handler_slot!(
    LookupResourceHandler<S>,
    ListResourcesContext,
    String,
    Option<neutral::Resource>
);

handler_slot!(
    LookupResourceTemplateHandler<S>,
    ListResourceTemplatesContext,
    String,
    Option<neutral::ResourceTemplate>
);

/// Lists the capabilities actually registered, which is the question worth
/// asking of a router. Unbounded in `S` on purpose: requiring `Debug` of the
/// user's server type would stop anything holding a router from deriving its
/// own.
impl<S> core::fmt::Debug for MethodRouter<S> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut registered: Vec<&str> = Vec::new();
        for (name, present) in [
            ("list_tools", self.list_tools.is_some()),
            ("call_tool", self.call_tool.is_some()),
            ("list_resources", self.list_resources.is_some()),
            ("read_resource", self.read_resource.is_some()),
            (
                "list_resource_templates",
                self.list_resource_templates.is_some(),
            ),
            ("list_prompts", self.list_prompts.is_some()),
            ("get_prompt", self.get_prompt.is_some()),
            ("complete", self.complete.is_some()),
        ] {
            if present {
                registered.push(name);
            }
        }
        f.debug_struct("MethodRouter")
            .field("registered", &registered)
            .finish_non_exhaustive()
    }
}

/// Per-method handler table, generic over the server type `S`.
pub struct MethodRouter<S> {
    lookup_resource_template: Option<LookupResourceTemplateHandler<S>>,
    lookup_resource: Option<LookupResourceHandler<S>>,
    lookup_prompt: Option<LookupPromptHandler<S>>,
    lookup_tool: Option<LookupToolHandler<S>>,
    list_tools: Option<ListToolsHandler<S>>,
    call_tool: Option<CallToolHandler<S>>,
    list_resources: Option<ListResourcesHandler<S>>,
    read_resource: Option<ReadResourceHandler<S>>,
    list_resource_templates: Option<ListResourceTemplatesHandler<S>>,
    list_prompts: Option<ListPromptsHandler<S>>,
    get_prompt: Option<GetPromptHandler<S>>,
    complete: Option<CompleteHandler<S>>,
    logging: bool,
    /// What each registered capability says of its notifications.
    flags: Flags<S>,
    /// Starts and stops watching a resource ([`WithResources::watch_resource`]).
    watch: Option<WatchHandler<S>>,
    /// Typed interceptors, outermost first ([`crate::intercept`]).
    interceptors: Arc<[Arc<dyn Interceptor>]>,
    /// Tool transforms, in the order added, and the definitions they made
    /// ([`crate::tool_transform`]). `None` until the first is added.
    tool_transforms: Option<ToolTransforms>,
}

/// The transforms a router applies to its tools, with the lookups they
/// derived, so each call's lookup returns the same `Arc` while its tool's
/// definition doesn't change (the dispatcher's validator cache is keyed by
/// it).
#[derive(Clone)]
struct ToolTransforms {
    transforms: Arc<[Arc<dyn ToolTransform>]>,
    derived: crate::catalog::DerivedTools,
}

/// Starts or stops watching a resource URI for a subscriber.
type WatchHandler<S> = Arc<dyn Fn(S, WatchEvent) -> BoxFuture<'static, ()> + Send + Sync>;

/// Per capability, how to ask the server whether it announces changes.
struct Flags<S> {
    tools_list_changed: Option<fn(&S) -> bool>,
    prompts_list_changed: Option<fn(&S) -> bool>,
    resources_list_changed: Option<fn(&S) -> bool>,
    resources_subscribe: Option<fn(&S) -> bool>,
}

impl<S> Default for Flags<S> {
    fn default() -> Self {
        Self {
            tools_list_changed: None,
            prompts_list_changed: None,
            resources_list_changed: None,
            resources_subscribe: None,
        }
    }
}

/// What a server's capabilities say about notifications: the `listChanged`
/// and `subscribe` flags it advertises.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CapabilityFlags {
    /// `tools.listChanged`.
    pub tools_list_changed: bool,
    /// `prompts.listChanged`.
    pub prompts_list_changed: bool,
    /// `resources.listChanged`.
    pub resources_list_changed: bool,
    /// `resources.subscribe`.
    pub resources_subscribe: bool,
}

impl<S> Default for MethodRouter<S> {
    fn default() -> Self {
        Self {
            lookup_resource_template: None,
            lookup_resource: None,
            lookup_prompt: None,
            lookup_tool: None,
            list_tools: None,
            call_tool: None,
            list_resources: None,
            read_resource: None,
            list_resource_templates: None,
            list_prompts: None,
            get_prompt: None,
            complete: None,
            logging: false,
            flags: Flags::default(),
            watch: None,
            interceptors: Arc::from([]),
            tool_transforms: None,
        }
    }
}

/// Emit a `pub(crate) fn $name(&self, server, ctx, params) -> Option<BoxFuture>`
/// that runs the registered handler in `self.$field` (if present) behind the
/// typed interceptors.
macro_rules! intercepted_fn {
    ($name:ident, $field:ident, $hook:ident, $ctx:ty, $params:ty, $result:ty) => {
        pub(crate) fn $name(
            &self,
            server: S,
            ctx: $ctx,
            params: $params,
        ) -> Option<BoxFuture<'static, McpResult<$result>>> {
            self.intercept(&self.$field, hooks::$hook, server, ctx, params)
        }
    };
}

/// Emit a `pub(crate) fn $name(&self, server, ctx, params) -> Option<BoxFuture>`
/// that invokes the registered handler in `self.$field`, if present.
macro_rules! dispatch_fn {
    ($name:ident, $field:ident, $ctx:ty, $params:ty, $result:ty) => {
        pub(crate) fn $name(
            &self,
            server: S,
            ctx: $ctx,
            params: $params,
        ) -> Option<BoxFuture<'static, McpResult<$result>>> {
            self.$field.as_ref().map(|h| h(server, ctx, params))
        }
    };
}

impl<S: McpServerCore> MethodRouter<S> {
    /// Add `interceptor` inside those already added (see [`crate::intercept`]).
    #[must_use]
    pub fn with_interceptor(mut self, interceptor: Arc<dyn Interceptor>) -> Self {
        let mut chain = self.interceptors.to_vec();
        chain.push(interceptor);
        self.interceptors = chain.into();
        self
    }

    /// Add `transform` after those already added: it sees each definition
    /// as they left it, and each call before they do (see
    /// [`crate::tool_transform`]).
    #[must_use]
    pub fn with_tool_transform(mut self, transform: Arc<dyn ToolTransform>) -> Self {
        let state = self.tool_transforms.take();
        let mut chain = state
            .as_ref()
            .map(|t| t.transforms.to_vec())
            .unwrap_or_default();
        chain.push(transform);
        self.tool_transforms = Some(ToolTransforms {
            transforms: chain.into(),
            // What was derived under the old chain is stale under this one.
            derived: crate::catalog::DerivedTools::new(),
        });
        self
    }

    /// `handler` behind the interceptors, if it is registered.
    fn intercept<C, P, R>(
        &self,
        handler: &Option<Slot<S, C, P, R>>,
        hook: crate::intercept::Hook<C, P, R>,
        server: S,
        ctx: C,
        params: P,
    ) -> Option<BoxFuture<'static, McpResult<R>>>
    where
        C: Send + 'static,
        P: Send + 'static,
        R: Send + 'static,
    {
        let handler = Arc::clone(handler.as_ref()?);
        if self.interceptors.is_empty() {
            return Some(handler(server, ctx, params));
        }
        let terminal: crate::intercept::Terminal<C, P, R> =
            Arc::new(move |ctx, params| handler(server.clone(), ctx, params));
        Some(
            crate::intercept::Next::new(Arc::clone(&self.interceptors), hook, terminal)
                .run(ctx, params),
        )
    }

    dispatch_fn!(
        dispatch_lookup_resource_template,
        lookup_resource_template,
        ListResourceTemplatesContext,
        String,
        Option<neutral::ResourceTemplate>
    );

    dispatch_fn!(
        dispatch_lookup_resource,
        lookup_resource,
        ListResourcesContext,
        String,
        Option<neutral::Resource>
    );

    dispatch_fn!(
        dispatch_lookup_prompt,
        lookup_prompt,
        ListPromptsContext,
        String,
        Option<neutral::Prompt>
    );

    /// Look a tool up by name, as the transforms define it.
    pub(crate) fn dispatch_lookup_tool(
        &self,
        server: S,
        ctx: ListToolsContext,
        name: String,
    ) -> Option<BoxFuture<'static, McpResult<Option<Arc<neutral::Tool>>>>> {
        let lookup = self.lookup_tool.as_ref()?(server, ctx, name);
        let Some(state) = self.tool_transforms.clone() else {
            return Some(lookup);
        };
        Some(Box::pin(async move {
            Ok(lookup.await?.map(|tool| {
                state
                    .derived
                    .get_or_derive(tool.name.clone(), &tool, |own| {
                        let mut copy = own.clone();
                        crate::tool_transform::define_all(&state.transforms, &mut copy);
                        copy
                    })
            }))
        }))
    }

    /// An empty router — no capabilities registered.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the `tools/*` methods. Available only when `S: WithTools`; the
    /// bound is erased into the stored closures so the dispatcher stays generic
    /// over plain `McpServerCore`.
    #[must_use]
    pub fn with_tools(mut self) -> Self
    where
        S: WithTools,
    {
        self.lookup_tool = Some(Arc::new(|server: S, ctx, name| {
            Box::pin(async move { server.lookup_tool(&ctx, name).await })
        }));
        self.list_tools = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.list_tools(&ctx, params).await })
        }));
        self.call_tool = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.call_tool(&ctx, params).await })
        }));
        self.flags.tools_list_changed = Some(|server: &S| server.tools_list_changed());
        self
    }

    /// Register the `resources/*` methods. Available only when `S: WithResources`.
    #[must_use]
    pub fn with_resources(mut self) -> Self
    where
        S: WithResources,
    {
        self.lookup_resource = Some(Arc::new(|server: S, ctx, name| {
            Box::pin(async move { server.lookup_resource(&ctx, name).await })
        }));
        self.list_resources = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.list_resources(&ctx, params).await })
        }));
        self.read_resource = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.read_resource(&ctx, params).await })
        }));
        self.lookup_resource_template = Some(Arc::new(|server: S, ctx, name| {
            Box::pin(async move { server.lookup_resource_template(&ctx, name).await })
        }));
        self.list_resource_templates = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.list_resource_templates(&ctx, params).await })
        }));
        self.flags.resources_list_changed = Some(|server: &S| server.resources_list_changed());
        self.flags.resources_subscribe = Some(|server: &S| server.resources_subscribe());
        self.watch = Some(Arc::new(|server: S, event| {
            Box::pin(async move {
                match event {
                    WatchEvent::Start(ctx, uri) => server.watch_resource(&ctx, uri).await,
                    WatchEvent::Stop(subscriber, uri) => {
                        server.unwatch_resource(&subscriber, uri).await;
                    }
                }
            })
        }));
        self
    }

    /// Register the `prompts/*` methods. Available only when `S: WithPrompts`.
    #[must_use]
    pub fn with_prompts(mut self) -> Self
    where
        S: WithPrompts,
    {
        self.lookup_prompt = Some(Arc::new(|server: S, ctx, name| {
            Box::pin(async move { server.lookup_prompt(&ctx, name).await })
        }));
        self.list_prompts = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.list_prompts(&ctx, params).await })
        }));
        self.get_prompt = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.get_prompt(&ctx, params).await })
        }));
        self.flags.prompts_list_changed = Some(|server: &S| server.prompts_list_changed());
        self
    }

    /// Register `completion/complete`. Available only when `S: WithCompletions`.
    #[must_use]
    pub fn with_completions(mut self) -> Self
    where
        S: WithCompletions,
    {
        self.complete = Some(Arc::new(|server: S, ctx, params| {
            Box::pin(async move { server.complete(&ctx, params).await })
        }));
        self
    }

    /// Enable the `logging` capability (framework-implemented, no handler
    /// trait): handlers gain a live `ctx.log` when the client opts in —
    /// `logging/setLevel` per session on `2025-11-25`, the per-request
    /// `_meta` `io.modelcontextprotocol/logLevel` on the draft (where the
    /// feature is deprecated by SEP-2577 but remains functional).
    #[must_use]
    pub fn with_logging(mut self) -> Self {
        self.logging = true;
        self
    }

    /// The notification flags `server` advertises for the capabilities this
    /// router serves (all `false` for one it doesn't).
    #[must_use]
    pub fn capability_flags(&self, server: &S) -> CapabilityFlags {
        let ask = |flag: Option<fn(&S) -> bool>| flag.is_some_and(|f| f(server));
        CapabilityFlags {
            tools_list_changed: ask(self.flags.tools_list_changed),
            prompts_list_changed: ask(self.flags.prompts_list_changed),
            resources_list_changed: ask(self.flags.resources_list_changed),
            resources_subscribe: ask(self.flags.resources_subscribe),
        }
    }

    /// Start or stop a watch on `server`, when it serves resources.
    pub(crate) fn dispatch_watch(
        &self,
        server: S,
        event: WatchEvent,
    ) -> Option<BoxFuture<'static, ()>> {
        self.watch.as_ref().map(|watch| watch(server, event))
    }

    /// Whether `tools/*` is served (drives capability advertisement).
    #[must_use]
    pub fn has_tools(&self) -> bool {
        self.list_tools.is_some()
    }

    /// Whether `resources/*` is served.
    #[must_use]
    pub fn has_resources(&self) -> bool {
        self.list_resources.is_some()
    }

    /// Whether `prompts/*` is served.
    #[must_use]
    pub fn has_prompts(&self) -> bool {
        self.list_prompts.is_some()
    }

    /// Whether `completion/complete` is served.
    #[must_use]
    pub fn has_completions(&self) -> bool {
        self.complete.is_some()
    }

    /// Whether the `logging` capability is enabled.
    #[must_use]
    pub fn has_logging(&self) -> bool {
        self.logging
    }

    /// `handler` behind the interceptors, taking an already-cloned `Arc` to
    /// avoid a redundant refcount bump when no interceptors are installed.
    fn intercept_arc<C, P, R>(
        &self,
        handler: Slot<S, C, P, R>,
        hook: crate::intercept::Hook<C, P, R>,
        server: S,
        ctx: C,
        params: P,
    ) -> BoxFuture<'static, McpResult<R>>
    where
        C: Send + 'static,
        P: Send + 'static,
        R: Send + 'static,
    {
        if self.interceptors.is_empty() {
            return handler(server, ctx, params);
        }
        let terminal: crate::intercept::Terminal<C, P, R> =
            Arc::new(move |ctx, params| handler(server.clone(), ctx, params));
        crate::intercept::Next::new(Arc::clone(&self.interceptors), hook, terminal).run(ctx, params)
    }

    /// Run a `tools/list` through the interceptors to the handler, whose
    /// page the transforms define before any interceptor sees it.
    pub(crate) fn dispatch_list_tools(
        &self,
        server: S,
        ctx: ListToolsContext,
        params: neutral::ListParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ListToolsResult>>> {
        let handler: ListToolsHandler<S> = match &self.tool_transforms {
            None => {
                return self.intercept(&self.list_tools, hooks::list_tools, server, ctx, params);
            }
            Some(state) => {
                let handler = Arc::clone(self.list_tools.as_ref()?);
                let transforms = Arc::clone(&state.transforms);
                Arc::new(move |server, ctx, params| {
                    let page = handler(server, ctx, params);
                    let transforms = Arc::clone(&transforms);
                    Box::pin(async move {
                        let mut page = page.await?;
                        for tool in &mut page.tools {
                            crate::tool_transform::define_all(&transforms, tool);
                        }
                        Ok(page)
                    })
                })
            }
        };
        Some(self.intercept_arc(handler, hooks::list_tools, server, ctx, params))
    }
    /// Run a `tools/call` through the interceptors to the handler.
    ///
    /// A tool that ran and failed is a result the model reads, not a protocol
    /// error, whichever way the handler (or an interceptor) said so: a
    /// `tool_execution_failed` error becomes an `isError` result inside the
    /// terminal handler so outer redaction interceptors always inspect the
    /// final `CallToolResult`, and missing scopes become the step-up refusal.
    pub(crate) fn dispatch_call_tool(
        &self,
        server: S,
        ctx: CallToolContext,
        params: neutral::CallToolParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::CallToolResult>>> {
        let challenge = ctx
            .base
            .extensions
            .get::<turbomcp_service::ScopeChallenge>()
            .cloned();
        let handler = Arc::clone(self.call_tool.as_ref()?);
        let call = if self.interceptors.is_empty() && self.tool_transforms.is_none() {
            handler(server, ctx, params)
        } else {
            let transforms = self
                .tool_transforms
                .as_ref()
                .map(|state| Arc::clone(&state.transforms));
            let terminal: CallToolHandler<S> = Arc::new(move |server, mut ctx, mut params| {
                if let Some(transforms) = &transforms {
                    for transform in transforms.iter().rev() {
                        if let Err(e) = transform.call(&mut ctx, &mut params) {
                            let answer = crate::IntoCallToolResult::into_call_tool_result_for(
                                McpResult::<neutral::CallToolResult>::Err(e),
                                &ctx,
                            );
                            return Box::pin(std::future::ready(answer));
                        }
                    }
                }
                let fut = handler(server, ctx, params);
                Box::pin(async move { normalize_tool_execution_failed(fut.await) })
            });
            self.intercept_arc(terminal, hooks::call_tool, server, ctx, params)
        };
        Some(Box::pin(async move {
            match call.await {
                Err(e) => match e.kind() {
                    McpErrorKind::ToolExecutionFailed { .. } => {
                        Ok(crate::response::tool_error(&e, e.to_string()))
                    }
                    McpErrorKind::InsufficientScope(scopes) => {
                        Ok(scope_refusal(challenge.as_ref(), scopes.clone()))
                    }
                    _ => Err(e),
                },
                other => other,
            }
        }))
    }
    intercepted_fn!(
        dispatch_list_resources,
        list_resources,
        list_resources,
        ListResourcesContext,
        neutral::ListParams,
        neutral::ListResourcesResult
    );
    /// Run a `resources/read` through the interceptors to the handler.
    /// Missing scopes stay a protocol error, and also fill the step-up
    /// challenge, as a tool's do.
    pub(crate) fn dispatch_read_resource(
        &self,
        server: S,
        ctx: ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::ReadResourceResult>>> {
        let challenge = scope_challenge(&ctx.base);
        let read = self.intercept(
            &self.read_resource,
            hooks::read_resource,
            server,
            ctx,
            params,
        )?;
        Some(challenging(challenge, read))
    }
    intercepted_fn!(
        dispatch_list_resource_templates,
        list_resource_templates,
        list_resource_templates,
        ListResourceTemplatesContext,
        neutral::ListParams,
        neutral::ListResourceTemplatesResult
    );
    intercepted_fn!(
        dispatch_list_prompts,
        list_prompts,
        list_prompts,
        ListPromptsContext,
        neutral::ListParams,
        neutral::ListPromptsResult
    );
    /// Run a `prompts/get` through the interceptors to the handler, filling
    /// the step-up challenge as [`dispatch_read_resource`](Self::dispatch_read_resource) does.
    pub(crate) fn dispatch_get_prompt(
        &self,
        server: S,
        ctx: GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> Option<BoxFuture<'static, McpResult<neutral::GetPromptResult>>> {
        let challenge = scope_challenge(&ctx.base);
        let get = self.intercept(&self.get_prompt, hooks::get_prompt, server, ctx, params)?;
        Some(challenging(challenge, get))
    }
    intercepted_fn!(
        dispatch_complete,
        complete,
        complete,
        CompleteContext,
        neutral::CompleteParams,
        neutral::CompleteResult
    );
}
