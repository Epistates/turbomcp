//! The user-facing server traits: one required core trait plus one trait per
//! capability. A server *is* what it implements — the [`MethodRouter`] derives
//! advertised capabilities from which of these are present, so there is no way
//! for declared capabilities to drift from actual handlers.
//!
//! Capability methods use native async-fn-in-trait (RPITIT) and speak
//! [`turbomcp_protocol::neutral`] types, never wire types. That is what lets a
//! second wire version be added without touching a single handler.
//!
//! [`MethodRouter`]: crate::MethodRouter

use core::future::Future;
use std::sync::Arc;

use turbomcp_core::{Implementation, McpResult, ProtocolVersion};
use turbomcp_protocol::neutral;

use crate::Subscriber;
use crate::context::{
    CallToolContext, CompleteContext, GetPromptContext, ListPromptsContext,
    ListResourceTemplatesContext, ListResourcesContext, ListToolsContext, ReadResourceContext,
    WatchContext,
};

/// The required server trait. Every server implements this; capability traits
/// (`WithTools`, …) are added à la carte.
///
/// `Clone + Send + Sync + 'static`: the dispatcher clones the server per request
/// and the handler runs on a spawned task. Keep the server cheap to clone (wrap
/// shared state in `Arc`).
pub trait McpServerCore: Clone + Send + Sync + 'static {
    /// Identity of this server implementation (name, version, optional title).
    fn server_info(&self) -> Implementation;

    /// Protocol versions this server accepts. Defaults to
    /// [`ProtocolVersion::SUPPORTED`] (the current stable set).
    fn supported_versions(&self) -> &'static [ProtocolVersion] {
        ProtocolVersion::SUPPORTED
    }

    /// Natural-language guidance returned to clients in discovery, to help an
    /// LLM use the server effectively. `None` by default.
    fn instructions(&self) -> Option<String> {
        None
    }

    /// A stateful (`2025-06-18`/`2025-11-25`) client is starting a session.
    /// `ctx` says who it is, what it supports, the revision negotiated and
    /// whom it authenticated as. Return an error to refuse it: the client
    /// gets that error as the handshake's answer and no session is created.
    /// The default accepts everyone.
    ///
    /// `2026-07-28` has no handshake: each request carries the client's
    /// identity and capabilities itself, so gate those per request (a
    /// `tower` layer or an interceptor). To set up state for a session,
    /// observe its start with `ServerBuilder::with_session_observer`.
    fn on_initialize(
        &self,
        ctx: &crate::InitializeContext,
    ) -> impl core::future::Future<Output = turbomcp_core::McpResult<()>> + Send {
        let _ = ctx;
        core::future::ready(Ok(()))
    }

    /// A client cancelled request `request_id` (`notifications/cancelled`),
    /// with its stated `reason`; `ctx` says which client (an id is only
    /// unique within its session). The request's handler has already been
    /// told (its `ctx.base.cancellation` fired); this is for the server as a
    /// whole: auditing, metrics. The default does nothing. Keep it quick: it
    /// runs as the notification is read.
    fn on_cancelled(
        &self,
        ctx: &crate::CancelledContext,
        request_id: &turbomcp_core::RequestId,
        reason: Option<&str>,
    ) {
        let _ = (ctx, request_id, reason);
    }

    /// Register the capabilities this server implements. Every
    /// [`ServerBuilder`](crate::ServerBuilder) starts from it, so
    /// `into_server()` means the same thing wherever it is called.
    ///
    /// `#[server]` writes this from the markers it finds. A hand-written server
    /// overrides it (`router.with_tools()`, …) or leaves it empty and chains
    /// the builder's `with_*` methods instead.
    #[must_use]
    fn register(&self, router: crate::MethodRouter<Self>) -> crate::MethodRouter<Self>
    where
        Self: Sized,
    {
        router
    }
}

/// Implement to serve tools (`tools/list`, `tools/call`).
pub trait WithTools: McpServerCore {
    /// Whether this server announces `notifications/tools/list_changed`
    /// (advertised as `tools.listChanged`). `true` by default: the
    /// [`ServerNotifier`](crate::ServerNotifier) sends it. A server relaying
    /// another (a gateway) says what that one does.
    fn tools_list_changed(&self) -> bool {
        true
    }

    /// The tool a `tools/call` names, as `tools/list` would describe it to
    /// this caller, or `None` for no such tool.
    ///
    /// Every call is looked up first: its input schema validates the
    /// arguments, and its metadata feeds scopes, visibility and task support.
    /// `None` answers the call with the spec's unknown-tool error, so a tool
    /// served but never listed must be returned here. The default walks
    /// `list_tools` (bounded, advancing pages); `#[server]` generates an
    /// indexed override, and a hand-written catalogue of any size should
    /// provide one.
    ///
    /// Shared, not copied: a tool every call looks up is one allocation for
    /// the server's life (as `#[server]`'s are), and the dispatcher reuses
    /// its compiled input schema while the same `Arc` comes back.
    fn lookup_tool(
        &self,
        ctx: &ListToolsContext,
        name: String,
    ) -> impl Future<Output = McpResult<Option<Arc<neutral::Tool>>>> + Send {
        async move {
            crate::catalog::find(
                |params| async move {
                    let page = self.list_tools(ctx, params).await?;
                    Ok((page.tools, page.next_cursor))
                },
                |tool: &neutral::Tool| tool.name == name,
            )
            .await
            .map(|found| found.map(Arc::new))
        }
    }

    /// Enumerate available tools. `params.cursor` continues a prior page.
    ///
    /// Return tools in a **deterministic order** across calls (the spec
    /// SHOULD: stable ordering enables client-side caching and improves LLM
    /// prompt-cache hit rates). `#[server]`-generated impls list tools in
    /// declaration order, which satisfies this.
    fn list_tools(
        &self,
        ctx: &ListToolsContext,
        params: neutral::ListParams,
    ) -> impl Future<Output = McpResult<neutral::ListToolsResult>> + Send;

    /// Invoke a tool. Per spec, tool-level failure is reported via
    /// [`neutral::CallToolResult::error`] (so the model can self-correct), not
    /// as a JSON-RPC error.
    fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> impl Future<Output = McpResult<neutral::CallToolResult>> + Send;
}

/// Implement to serve resources (`resources/list`, `resources/read`, and
/// optionally `resources/templates/list`).
pub trait WithResources: McpServerCore {
    /// Whether this server announces `notifications/resources/list_changed`
    /// (`resources.listChanged`). `true` by default, as for tools.
    fn resources_list_changed(&self) -> bool {
        true
    }

    /// Whether clients may subscribe to resources (`resources.subscribe`):
    /// `resources/subscribe` on the stateful revisions, a URI in a
    /// `subscriptions/listen` filter on `2026-07-28`. `true` by default: the
    /// server delivers `notifications/resources/updated` to subscribers of
    /// whatever URI the [`ServerNotifier`](crate::ServerNotifier) names.
    fn resources_subscribe(&self) -> bool {
        true
    }

    /// `ctx.subscriber` started watching `uri`: the place to start watching
    /// the source (a file watcher, an upstream subscription). Called once
    /// per URI and subscriber, however many of its sessions' subscriptions
    /// and listen streams name the URI, until
    /// [`unwatch_resource`](Self::unwatch_resource). Several subscribers
    /// watching one URI each call it: a server that watches a source once
    /// for all of them counts them. The subscriber is what
    /// [`ServerNotifier::resource_updated_to`](crate::ServerNotifier::resource_updated_to)
    /// picks by, for a change only some subscribers may hear, and
    /// `ctx.base` is the request that subscribed, for a lookup on its
    /// caller's behalf. The default does nothing.
    fn watch_resource(&self, ctx: &WatchContext, uri: String) -> impl Future<Output = ()> + Send {
        let _ = (ctx, uri);
        core::future::ready(())
    }

    /// `subscriber` stopped watching `uri` (it unsubscribed, or its session
    /// or last stream naming the URI ended). The default does nothing.
    fn unwatch_resource(
        &self,
        subscriber: &Subscriber,
        uri: String,
    ) -> impl Future<Output = ()> + Send {
        let _ = (subscriber, uri);
        core::future::ready(())
    }

    /// The resource template matching `uri`, or `None`. Consulted, after
    /// [`lookup_resource`](Self::lookup_resource), to find the component a
    /// visibility policy judges a read by. The default walks
    /// `list_resource_templates`; `#[server]` generates an override.
    fn lookup_resource_template(
        &self,
        ctx: &ListResourceTemplatesContext,
        uri: String,
    ) -> impl Future<Output = McpResult<Option<neutral::ResourceTemplate>>> + Send {
        async move {
            crate::catalog::find(
                |params| async move {
                    let page = self.list_resource_templates(ctx, params).await?;
                    Ok((page.resource_templates, page.next_cursor))
                },
                |template: &neutral::ResourceTemplate| {
                    crate::__macro_support::match_uri_template(&template.uri_template, &uri)
                        .is_some()
                },
            )
            .await
        }
    }

    /// The resource listed at exactly `uri`, or `None`. Consulted to find the
    /// component a visibility policy judges a read by; without a policy a
    /// read reaches [`read_resource`](Self::read_resource) either way. The
    /// default walks `list_resources`; `#[server]` generates an override.
    fn lookup_resource(
        &self,
        ctx: &ListResourcesContext,
        uri: String,
    ) -> impl Future<Output = McpResult<Option<neutral::Resource>>> + Send {
        async move {
            crate::catalog::find(
                |params| async move {
                    let page = self.list_resources(ctx, params).await?;
                    Ok((page.resources, page.next_cursor))
                },
                |resource: &neutral::Resource| resource.uri == uri,
            )
            .await
        }
    }

    /// Enumerate concrete resources. `params.cursor` continues a prior page.
    fn list_resources(
        &self,
        ctx: &ListResourcesContext,
        params: neutral::ListParams,
    ) -> impl Future<Output = McpResult<neutral::ListResourcesResult>> + Send;

    /// Read a resource by URI.
    fn read_resource(
        &self,
        ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> impl Future<Output = McpResult<neutral::ReadResourceResult>> + Send;

    /// Enumerate resource templates (RFC 6570 URI Templates). Defaults to an
    /// empty list, so servers exposing only concrete resources need not override
    /// it; `resources/templates/list` is still answered (with no templates).
    fn list_resource_templates(
        &self,
        _ctx: &ListResourceTemplatesContext,
        _params: neutral::ListParams,
    ) -> impl Future<Output = McpResult<neutral::ListResourceTemplatesResult>> + Send {
        core::future::ready(Ok(neutral::ListResourceTemplatesResult::default()))
    }
}

/// Implement to serve prompts (`prompts/list`, `prompts/get`).
pub trait WithPrompts: McpServerCore {
    /// Whether this server announces `notifications/prompts/list_changed`
    /// (`prompts.listChanged`). `true` by default, as for tools.
    fn prompts_list_changed(&self) -> bool {
        true
    }

    /// The prompt a `prompts/get` names, as `prompts/list` would describe it
    /// to this caller, or `None` for no such prompt. The default walks
    /// `list_prompts`; `#[server]` generates an indexed override.
    fn lookup_prompt(
        &self,
        ctx: &ListPromptsContext,
        name: String,
    ) -> impl Future<Output = McpResult<Option<neutral::Prompt>>> + Send {
        async move {
            crate::catalog::find(
                |params| async move {
                    let page = self.list_prompts(ctx, params).await?;
                    Ok((page.prompts, page.next_cursor))
                },
                |prompt: &neutral::Prompt| prompt.name == name,
            )
            .await
        }
    }

    /// Enumerate available prompts. `params.cursor` continues a prior page.
    fn list_prompts(
        &self,
        ctx: &ListPromptsContext,
        params: neutral::ListParams,
    ) -> impl Future<Output = McpResult<neutral::ListPromptsResult>> + Send;

    /// Render a prompt to a message sequence, applying `params.arguments`.
    fn get_prompt(
        &self,
        ctx: &GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> impl Future<Output = McpResult<neutral::GetPromptResult>> + Send;
}

/// Implement to serve argument autocompletion (`completion/complete`).
pub trait WithCompletions: McpServerCore {
    /// Suggest completions for the partially-typed argument in `params`.
    fn complete(
        &self,
        ctx: &CompleteContext,
        params: neutral::CompleteParams,
    ) -> impl Future<Output = McpResult<neutral::CompleteResult>> + Send;
}
