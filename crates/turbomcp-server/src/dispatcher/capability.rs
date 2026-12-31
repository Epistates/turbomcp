//! Capability dispatch: the one generic path both protocol versions share.
//!
//! [`WireFamily`] selects the per-version result types; [`dispatch_capability`]
//! parses the request, builds the per-RPC context (client handle, progress,
//! logging), awaits the registered handler, and widens the neutral result to
//! the active wire. MRTR turn handling ([`mrtr_handle`]/[`finish_mrtr`],
//! SEP-2322) lives here because it is part of that dispatch contract.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use turbomcp_core::{
    CancellationToken, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, McpError, McpErrorKind,
    McpResult, ObservedHeaders, ProtocolVersion, RequestContext, RequestId, SessionId, meta,
};
use turbomcp_protocol::v2025_06_18::types as v0618;
use turbomcp_protocol::v2025_11_25::types as legacy;
use turbomcp_protocol::v2026_07_28::types as v0728;
use turbomcp_protocol::{methods, neutral};
use turbomcp_service::spi::mcp_headers;

use crate::context::{
    CallToolContext, CompleteContext, GetPromptContext, ListPromptsContext,
    ListResourceTemplatesContext, ListResourcesContext, ListToolsContext, ReadResourceContext,
};
use crate::logging::LogSender;
use crate::mrtr::{ClientHandle, StateSealer, rejected_state};
use crate::progress::ProgressReporter;
use crate::router::MethodRouter;
use crate::task_handle::{TaskHandle, TaskSlot, TaskStarter};
use crate::traits::McpServerCore;
use crate::visibility::{self, ComponentKind, VisibleComponent};

use super::params::{
    parse_call_tool_params, parse_complete_params, parse_get_prompt_params, parse_list_params,
    parse_read_resource_params,
};
use super::{Shared, argument_at, error_response_for, ok_value};
use crate::extension;
use crate::subscriptions::Route;

/// The context a list request's handler gets: `ctx`, carrying the cache
/// policy the result will get if the handler sets none (see
/// [`ListCacheDefault`](crate::composite::ListCacheDefault)).
fn list_context(
    ctx: &RequestContext,
    policy: neutral::CachePolicy,
    clamp_private: bool,
) -> RequestContext {
    let mut ctx = ctx.clone();
    let mut policy = policy;
    if clamp_private {
        policy.scope = neutral::CacheScope::Private;
    }
    ctx.extensions
        .insert(crate::composite::ListCacheDefault(policy));
    ctx
}

/// Fill the server's configured default cache policy (SEP-2549) into a
/// cacheable neutral result whose handler didn't set one. Applied on both wire
/// families — the legacy conversion has no cache fields and ignores the value.
fn with_cache_default<N>(
    fut: Option<BoxFuture<'static, Result<N, McpError>>>,
    policy: neutral::CachePolicy,
    clamp_private: bool,
) -> Option<BoxFuture<'static, Result<N, McpError>>>
where
    N: neutral::Cacheable + Send + 'static,
{
    fut.map(|f| {
        async move {
            f.await.map(|mut n| {
                let effective = n.cache_policy_mut().get_or_insert(policy);
                if clamp_private && effective.scope == neutral::CacheScope::Public {
                    effective.scope = neutral::CacheScope::Private;
                }
                n
            })
        }
        .boxed()
    })
}

/// Await a registered handler's future and widen its neutral result to the
/// active wire type `W`. A `None` future means the capability isn't registered
/// (e.g. `resources/read` on a tools-only server) → `method_not_found`.
async fn finish<N, W>(
    id: RequestId,
    method: &str,
    version: &ProtocolVersion,
    fut: Option<BoxFuture<'static, Result<N, McpError>>>,
) -> JsonRpcMessage
where
    W: Serialize + From<N>,
{
    match fut {
        None => error_response_for(id, version, &McpError::method_not_found(method)),
        Some(f) => match f.await {
            Ok(result) => ok_value(id, &W::from(result)),
            Err(e) => error_response_for(id, version, &e),
        },
    }
}

/// The per-version wire surface: one associated type per capability result.
/// Both versions dispatch through the same generic path; only the
/// `From<neutral>` target differs (the conversions live in
/// `turbomcp_protocol::neutral`).
pub(super) trait WireFamily {
    /// Whether this wire family delivers client interaction via MRTR
    /// (`InputRequiredResult`); the legacy family uses inline bidi instead.
    const MRTR: bool;
    /// A version of this family, for the error codes that are version-split
    /// (resource-not-found renumbered `-32002` -> `-32602` at the 2026-07-28
    /// RC). Any member of the family answers identically.
    const VERSION: ProtocolVersion;
    type ListTools: Serialize + From<neutral::ListToolsResult>;
    type CallTool: Serialize + From<neutral::CallToolResult>;
    type ListResources: Serialize + From<neutral::ListResourcesResult>;
    type ListResourceTemplates: Serialize + From<neutral::ListResourceTemplatesResult>;
    type ReadResource: Serialize + From<neutral::ReadResourceResult>;
    type ListPrompts: Serialize + From<neutral::ListPromptsResult>;
    type GetPrompt: Serialize + From<neutral::GetPromptResult>;
    type Complete: Serialize + From<neutral::CompleteResult>;
}

/// `2026-07-28` (modern, stateless).
pub(super) struct DraftWire;

impl WireFamily for DraftWire {
    const MRTR: bool = true;
    const VERSION: ProtocolVersion = ProtocolVersion::V2026_07_28;
    type ListTools = v0728::ListToolsResult;
    type CallTool = v0728::CallToolResult;
    type ListResources = v0728::ListResourcesResult;
    type ListResourceTemplates = v0728::ListResourceTemplatesResult;
    type ReadResource = v0728::ReadResourceResult;
    type ListPrompts = v0728::ListPromptsResult;
    type GetPrompt = v0728::GetPromptResult;
    type Complete = v0728::CompleteResult;
}

/// `2025-11-25` (legacy, stateful).
pub(super) struct LegacyWire;

impl WireFamily for LegacyWire {
    const MRTR: bool = false;
    const VERSION: ProtocolVersion = ProtocolVersion::V2025_11_25;
    type ListTools = legacy::ListToolsResult;
    type CallTool = legacy::CallToolResult;
    type ListResources = legacy::ListResourcesResult;
    type ListResourceTemplates = legacy::ListResourceTemplatesResult;
    type ReadResource = legacy::ReadResourceResult;
    type ListPrompts = legacy::ListPromptsResult;
    type GetPrompt = legacy::GetPromptResult;
    type Complete = legacy::CompleteResult;
}

/// `2025-06-18` (the previous stable revision, stateful).
///
/// Same dispatch path as [`LegacyWire`] — same methods, same session model,
/// same inline-bidi client interaction. Only the result types differ, and only
/// by the fields `2025-11-25` added (`icons`, task support); the conversions
/// step down from the `2025-11-25` wire, see
/// [`v2025_06_18::convert`](turbomcp_protocol::v2025_06_18::convert).
pub(super) struct Legacy0618Wire;

impl WireFamily for Legacy0618Wire {
    const MRTR: bool = false;
    const VERSION: ProtocolVersion = ProtocolVersion::V2025_06_18;
    type ListTools = v0618::ListToolsResult;
    type CallTool = v0618::CallToolResult;
    type ListResources = v0618::ListResourcesResult;
    type ListResourceTemplates = v0618::ListResourceTemplatesResult;
    type ReadResource = v0618::ReadResourceResult;
    type ListPrompts = v0618::ListPromptsResult;
    type GetPrompt = v0618::GetPromptResult;
    type Complete = v0618::CompleteResult;
}

/// Apply the installed visibility policy to a list result before it is widened
/// to the wire.
fn with_visibility<N>(
    fut: Option<BoxFuture<'static, Result<N, McpError>>>,
    shared: &Shared,
    ctx: &RequestContext,
    filter: fn(&visibility::Policy, &RequestContext, &mut N),
) -> Option<BoxFuture<'static, Result<N, McpError>>>
where
    N: Send + 'static,
{
    let policy = shared.visibility.clone();
    if policy.is_none() {
        return fut;
    }
    let ctx = ctx.clone();
    fut.map(|f| {
        async move {
            f.await.map(|mut n| {
                filter(&policy, &ctx, &mut n);
                n
            })
        }
        .boxed()
    })
}

/// Run the extensions' list transforms after visibility and before the cache
/// policy is finalized. `transform` receives the neutral result by value so it
/// can mutate the entries its extension owns and hand the result back.
fn with_extension_list_transform<N>(
    fut: Option<BoxFuture<'static, Result<N, McpError>>>,
    shared: &Shared,
    version: &ProtocolVersion,
    ctx: &RequestContext,
    transform: impl FnOnce(
        N,
        Arc<Vec<Arc<dyn crate::extension::Extension>>>,
        ProtocolVersion,
        RequestContext,
    ) -> BoxFuture<'static, Result<N, McpError>>
    + Send
    + 'static,
) -> Option<BoxFuture<'static, Result<N, McpError>>>
where
    N: Send + 'static,
{
    if shared.extensions.is_empty() {
        return fut;
    }
    let extensions = Arc::clone(&shared.extensions);
    let version = version.clone();
    let ctx = ctx.clone();
    fut.map(|f| {
        async move {
            let result = f.await?;
            transform(result, extensions, version, ctx).await
        }
        .boxed()
    })
}

/// Enforce declared `io.turbomcp/scopes` metadata on a component (resource,
/// template, or prompt), demanding any missing scopes on [`ScopeChallenge`] so
/// Streamable HTTP answers with a `403 insufficient_scope` step-up challenge.
fn enforce_declared_scopes(
    ctx: &RequestContext,
    meta: &Map<String, Value>,
) -> Result<(), McpError> {
    let required: Vec<&str> = crate::visibility::declared_scopes(meta).collect();
    if !required.is_empty() && !ctx.has_scopes(&required) {
        let scopes: Vec<String> = required.into_iter().map(String::from).collect();
        if let Some(challenge) = ctx.extensions.get::<turbomcp_service::ScopeChallenge>() {
            challenge.demand(&scopes);
        }
        return Err(McpError::insufficient_scope(scopes));
    }
    Ok(())
}

/// Resource or matching template metadata resolved by catalog lookup.
enum LookedUpResource {
    Concrete(neutral::Resource),
    Template(neutral::ResourceTemplate),
}

impl LookedUpResource {
    fn kind_id_meta(&self) -> (ComponentKind, &str, &Map<String, Value>) {
        match self {
            Self::Concrete(r) => (ComponentKind::Resource, &r.uri, &r.meta),
            Self::Template(t) => (ComponentKind::ResourceTemplate, &t.uri_template, &t.meta),
        }
    }
}

async fn lookup_resource_component<S: McpServerCore>(
    router: &MethodRouter<S>,
    server: &S,
    ctx: &RequestContext,
    uri: &str,
) -> McpResult<Option<LookedUpResource>> {
    if let Some(fut) = router.dispatch_lookup_resource(
        server.clone(),
        ListResourcesContext::new(ctx.clone()),
        uri.into(),
    ) && let Some(r) = fut.await?
    {
        return Ok(Some(LookedUpResource::Concrete(r)));
    }
    if let Some(fut) = router.dispatch_lookup_resource_template(
        server.clone(),
        ListResourceTemplatesContext::new(ctx.clone()),
        uri.into(),
    ) && let Some(t) = fut.await?
    {
        return Ok(Some(LookedUpResource::Template(t)));
    }
    Ok(None)
}

/// Enforce SEP-2243's mirror rules for one `tools/call`: for every
/// `x-mcp-header` argument the tool declares, a value in `arguments` must
/// arrive with its `Mcp-Param-*` header, the header must decode to that value,
/// and a header with no value behind it is a mismatch too. "Any server that
/// processes the message body MUST validate that encoded header values, after
/// decoding if Base64-encoded, match the corresponding values in the request
/// body."
///
/// This is the one place that knows the schema, so it is the one place that
/// can check: the annotation may name a nested property, or one whose header
/// name differs from the property name. (The transport used to match headers
/// to top-level arguments by name, which waved a mismatched nested value
/// through and refused a correctly mirrored renamed one.) Headers the tool
/// doesn't declare are ignored, per the forwarding rule for intermediaries.
///
/// Skipped entirely unless the transport reported the mirrors it saw: only
/// Streamable HTTP has headers, and elsewhere the annotation is inert (the
/// spec lets non-HTTP transports ignore it).
#[cfg(any(test, fuzzing))]
pub(crate) fn check_header_mirrors(
    observed: Option<&ObservedHeaders>,
    params: &neutral::CallToolParams,
    tool: &neutral::Tool,
) -> McpResult<()> {
    let Some(observed) = observed else {
        return Ok(());
    };
    let headers = crate::catalog::HeaderSchemaMeta::from_schema(&tool.input_schema);
    check_header_mirrors_with(&headers, Some(observed), params)
}

fn check_header_mirrors_with(
    headers: &crate::catalog::HeaderSchemaMeta,
    observed: Option<&ObservedHeaders>,
    params: &neutral::CallToolParams,
) -> McpResult<()> {
    // Most tools declare no header parameter: short-circuit in O(1) from the
    // cached metadata without walking the schema.
    if headers.params.is_empty() {
        return Ok(());
    }
    let Some(observed) = observed else {
        return Ok(());
    };
    for param in headers.params.iter() {
        let header = &param.header;
        let mismatch = |why: &str| {
            Err(McpError::header_mismatch(format!(
                "Mcp-Param-{header} {why}"
            )))
        };
        // A `null` value has no header: "Client MUST omit the header … Server
        // MUST NOT expect the header", the same as an absent argument.
        let body = argument_at(&params.arguments, &param.path).filter(|v| !v.is_null());
        // A value no header can carry (an integer past the safe range, a
        // composite) breaks the annotation's own constraint: the arguments
        // are invalid, and "header is missing" would blame the client's
        // mirroring for it.
        let unmirrorable = |v: &Value| match v {
            Value::Array(_) | Value::Object(_) => true,
            Value::Number(n) => n
                .as_f64()
                .is_some_and(|f| f.fract() != 0.0 || f.abs() > 9_007_199_254_740_991.0),
            _ => false,
        };
        if let Some(body) = body
            && unmirrorable(body)
        {
            return Err(McpError::invalid_params(format!(
                "`{}` is a header parameter (Mcp-Param-{header}), so it must be a string, \
                 a boolean, or an integer within ±(2^53−1)",
                param.path.join(".")
            )));
        }
        match (body, observed.get(header)) {
            (None, None) => {}
            (Some(_), None) => return mismatch("header is missing"),
            (None, Some(_)) => return mismatch("header has no matching value in the request body"),
            (Some(_), Some(None)) => return mismatch("header contains invalid characters"),
            (Some(body), Some(Some(raw))) => {
                let Some(decoded) = mcp_headers::decode_value(raw) else {
                    return mismatch("header has a malformed Base64 sentinel");
                };
                if !mirrors(body, &decoded) {
                    return mismatch("header does not match the request body");
                }
            }
        }
    }
    Ok(())
}

/// Whether a decoded header value mirrors `body`. Integers compare
/// numerically: "servers SHOULD compare the header value and the body value
/// numerically rather than as strings (e.g., `42.0` and `42` are considered
/// equal)", so a Python client's `42.0` isn't a spurious mismatch.
fn mirrors(body: &Value, header: &str) -> bool {
    match body {
        Value::Number(n) => {
            const JS_SAFE: f64 = 9_007_199_254_740_991.0;
            let (Some(body), Ok(header)) = (n.as_f64(), header.trim().parse::<f64>()) else {
                return false;
            };
            body.fract() == 0.0 && body.abs() <= JS_SAFE && body == header
        }
        other => mcp_headers::render_argument(other).is_some_and(|rendered| rendered == header),
    }
}

/// Whether the installed visibility policy hides `uri`, for the paths that
/// address a resource without going through [`dispatch_capability`] — the
/// legacy `resources/subscribe` arm and the draft `subscriptions/listen` filter.
///
/// Both deliver `notifications/resources/updated`, so a policy that stops a
/// caller *reading* a resource has to stop them watching it change: the update
/// notification names the URI, and a stream of them is a side channel on a
/// resource the caller was refused.
///
/// A resource no lookup finds **is** treated as hidden when a policy is
/// installed: the policy can only judge what it can see, so what it can't see
/// is refused (deny by default).
pub(super) async fn resource_hidden<S: McpServerCore>(
    shared: &Shared,
    router: &MethodRouter<S>,
    server: &S,
    ctx: &RequestContext,
    uri: &str,
) -> McpResult<bool> {
    if shared.visibility.is_none() {
        return Ok(false);
    }
    Ok(
        match lookup_resource_component(router, server, ctx, uri).await? {
            Some(found) => {
                let (kind, id, meta) = found.kind_id_meta();
                policy_hides(shared, ctx, kind, id, meta)
            }
            None => true,
        },
    )
}

/// Whether the visibility policy (if any) hides a component the lookup found.
fn policy_hides(
    shared: &Shared,
    ctx: &RequestContext,
    kind: ComponentKind,
    id: &str,
    meta: &Map<String, Value>,
) -> bool {
    shared.visibility.as_ref().is_some_and(|policy| {
        !policy.is_visible(&VisibleComponent {
            kind,
            id,
            meta,
            request: ctx,
        })
    })
}

/// Why `completion/complete` must be refused for `reference`, if it must.
///
/// The ref is resolved for real, policy or not: "Invalid prompt name: `-32602`"
/// (completion.mdx §Error Handling) is a fact about the server, and it used to
/// hold only when a visibility policy happened to be installed. A `ref/resource`
/// names a listed resource's URI or a template's exact `uriTemplate` — matching
/// it as a concrete URI would let a template string accidentally expand against
/// another template. Hidden gets exactly the refusal unknown gets.
async fn completion_refusal<S: McpServerCore>(
    shared: &Shared,
    router: &MethodRouter<S>,
    server: &S,
    ctx: &RequestContext,
    reference: &neutral::CompletionReference,
) -> McpResult<Option<McpError>> {
    match reference {
        neutral::CompletionReference::Prompt { name, .. } => {
            let unknown = McpError::invalid_params(format!("unknown prompt: {name}"));
            let Some(fut) = router.dispatch_lookup_prompt(
                server.clone(),
                ListPromptsContext::new(ctx.clone()),
                name.clone(),
            ) else {
                return Ok(Some(unknown));
            };
            Ok(match fut.await? {
                Some(p) if !policy_hides(shared, ctx, ComponentKind::Prompt, &p.name, &p.meta) => {
                    None
                }
                _ => Some(unknown),
            })
        }
        neutral::CompletionReference::ResourceTemplate { uri, .. } => {
            let unknown = McpError::resource_not_found(uri.clone());
            if let Some(fut) = router.dispatch_lookup_resource(
                server.clone(),
                ListResourcesContext::new(ctx.clone()),
                uri.clone(),
            ) && let Some(r) = fut.await?
            {
                let hidden = policy_hides(shared, ctx, ComponentKind::Resource, &r.uri, &r.meta);
                return Ok(hidden.then_some(unknown));
            }
            let template = crate::catalog::find(
                |params| {
                    let listed = router.dispatch_list_resource_templates(
                        server.clone(),
                        ListResourceTemplatesContext::new(ctx.clone()),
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
                |t: &neutral::ResourceTemplate| t.uri_template == *uri,
            )
            .await?;
            Ok(match template {
                Some(t)
                    if !policy_hides(
                        shared,
                        ctx,
                        ComponentKind::ResourceTemplate,
                        &t.uri_template,
                        &t.meta,
                    ) =>
                {
                    None
                }
                _ => Some(unknown),
            })
        }
        // A reference kind this build cannot resolve to a component cannot be
        // checked, so it is refused rather than waved through.
        other => Ok(Some(McpError::invalid_params(format!(
            "unsupported completion reference: {other:?}"
        )))),
    }
}

pub(super) async fn dispatch_capability<S: McpServerCore, W: WireFamily>(
    server: S,
    router: &MethodRouter<S>,
    req: &JsonRpcRequest,
    ctx: &RequestContext,
    shared: &Shared,
    id: RequestId,
) -> JsonRpcMessage {
    let sealer = &shared.sealer;
    let method = req.method.as_str();
    let ctx = ctx.clone();
    let list_params = match parse_list_params(req.params.as_ref()) {
        Ok(params) => params,
        // Only a list method has a cursor to get wrong.
        Err(e) if method.ends_with("/list") => return error_response_for(id, &W::VERSION, &e),
        Err(_) => neutral::ListParams::new(),
    };
    match method {
        methods::request::TOOLS_LIST => {
            // Core Tasks (`2025-11-25`) advertise each tool's `taskSupport`.
            let task_support = (W::VERSION.has_core_tasks() && shared.tasks.is_some())
                .then_some(shared.undeclared_tasks);
            let extension_clamp = extension::caller_specific_lists(&shared.extensions, &W::VERSION);
            let clamp = shared.visibility.is_some() || extension_clamp;
            let list_ctx = list_context(&ctx, shared.cache.tools_list, clamp);
            let transform_params = list_params.clone();
            let fut = router
                .dispatch_list_tools(server, ListToolsContext::new(list_ctx), list_params)
                .map(|fut| match task_support {
                    Some(undeclared) => fut
                        .map(move |r| {
                            r.map(|r| super::legacy_tasks::with_task_support(r, undeclared))
                        })
                        .boxed(),
                    None => fut,
                });
            let fut = with_visibility(fut, shared, &ctx, visibility::filter_tools);
            let fut = with_extension_list_transform(
                fut,
                shared,
                &W::VERSION,
                &ctx,
                move |mut result, extensions, version, ctx| {
                    Box::pin(async move {
                        extension::transform_tools(
                            &extensions,
                            &version,
                            &mut result.tools,
                            &transform_params,
                            &ctx,
                        )
                        .await?;
                        Ok(result)
                    })
                },
            );
            let fut = with_cache_default(fut, shared.cache.tools_list, clamp);
            finish::<_, W::ListTools>(id, method, &W::VERSION, fut).await
        }
        methods::request::TOOLS_CALL => {
            let (params, tool) =
                match prepare_tool::<S, W>(&server, router, req, &ctx, shared, id.clone()).await {
                    Ok(prepared) => prepared,
                    Err(response) => return *response,
                };
            call_prepared_tool::<S, W>(
                server,
                router,
                req,
                &ctx,
                shared,
                PreparedToolCall { id, params, tool },
            )
            .await
        }
        methods::request::RESOURCES_LIST => {
            let extension_resources =
                extension::contributes_resources_for(&shared.extensions, &W::VERSION);
            let clamp = shared.visibility.is_some()
                || extension::caller_specific_lists(&shared.extensions, &W::VERSION);
            let transform_params = list_params.clone();
            let fut = router.dispatch_list_resources(
                server,
                ListResourcesContext::new(list_context(&ctx, shared.cache.resources_list, clamp)),
                list_params,
            );
            let fut = match fut {
                Some(fut) => Some(fut),
                None if extension_resources => {
                    Some(async { Ok(neutral::ListResourcesResult::default()) }.boxed())
                }
                None => None,
            };
            let fut = with_visibility(fut, shared, &ctx, visibility::filter_resources);
            let fut = with_extension_list_transform(
                fut,
                shared,
                &W::VERSION,
                &ctx,
                move |mut result, extensions, version, ctx| {
                    Box::pin(async move {
                        extension::transform_resources(
                            &extensions,
                            &version,
                            &mut result.resources,
                            &transform_params,
                            &ctx,
                        )
                        .await?;
                        Ok(result)
                    })
                },
            );
            let fut = with_cache_default(fut, shared.cache.resources_list, clamp);
            finish::<_, W::ListResources>(id, method, &W::VERSION, fut).await
        }
        methods::request::RESOURCES_TEMPLATES_LIST => {
            let extension_resources =
                extension::contributes_resources_for(&shared.extensions, &W::VERSION);
            let clamp = shared.visibility.is_some()
                || extension::caller_specific_lists(&shared.extensions, &W::VERSION);
            let transform_params = list_params.clone();
            let fut = router.dispatch_list_resource_templates(
                server,
                ListResourceTemplatesContext::new(list_context(
                    &ctx,
                    shared.cache.resource_templates_list,
                    clamp,
                )),
                list_params,
            );
            let fut = match fut {
                Some(fut) => Some(fut),
                None if extension_resources => {
                    Some(async { Ok(neutral::ListResourceTemplatesResult::default()) }.boxed())
                }
                None => None,
            };
            let fut = with_visibility(fut, shared, &ctx, visibility::filter_resource_templates);
            let fut = with_extension_list_transform(
                fut,
                shared,
                &W::VERSION,
                &ctx,
                move |mut result, extensions, version, ctx| {
                    Box::pin(async move {
                        extension::transform_resource_templates(
                            &extensions,
                            &version,
                            &mut result.resource_templates,
                            &transform_params,
                            &ctx,
                        )
                        .await?;
                        Ok(result)
                    })
                },
            );
            let fut = with_cache_default(fut, shared.cache.resource_templates_list, clamp);
            finish::<_, W::ListResourceTemplates>(id, method, &W::VERSION, fut).await
        }
        methods::request::RESOURCES_READ => {
            Box::pin(async {
                let params = match parse_read_resource_params(req.params.as_ref()) {
                    Ok(p) => p,
                    Err(e) => return error_response_for(id, &W::VERSION, &e),
                };
                let handle = match mrtr_handle::<W>(req, &ctx, shared).await {
                    Ok(h) => h,
                    Err(e) => return error_response_for(id, &W::VERSION, &e),
                };
                let uri = params.uri.clone();
                // A result that answered a retry depended on what the client was
                // asked and said: "Results from requests that include
                // `inputResponses` or `requestState` MUST NOT be cached", so it
                // gets no lifetime, whatever the default.
                let retried = req.params.as_ref().is_some_and(|p| {
                    p.get("inputResponses").is_some() || p.get("requestState").is_some()
                });
                // An extension that claims the URI owns the answer, before the
                // core router decides resources are absent. It also bypasses the
                // core visibility lookup: its own catalog policy decides.
                if let Some(result) =
                    extension::read_resource(&shared.extensions, &W::VERSION, &params.uri, &ctx)
                        .await
                {
                    let fut = async move {
                        let mut read = result?;
                        if read.contents.is_empty() {
                            return Err(McpError::resource_not_found(uri));
                        }
                        if retried {
                            *neutral::Cacheable::cache_policy_mut(&mut read) =
                                Some(neutral::CachePolicy::NO_CACHE);
                        }
                        Ok(read)
                    }
                    .boxed();
                    // Only a client that declared the extension reaches this
                    // path; a shared cache must not hand its result to anyone else.
                    let fut = with_cache_default(Some(fut), shared.cache.resources_read, true);
                    return finish_mrtr::<_, W::ReadResource>(
                        id,
                        MrtrTurn {
                            req,
                            identity: &ctx.identity,
                            version: &W::VERSION,
                            handle: &handle,
                            sealer,
                            mrtr_enabled: W::MRTR,
                        },
                        fut,
                    )
                    .await;
                }
                if !router.has_resources()
                    && !extension::contributes_resources_for(&shared.extensions, &W::VERSION)
                {
                    return error_response_for(
                        id,
                        &W::VERSION,
                        &McpError::method_not_found(method),
                    );
                }
                match lookup_resource_component(router, &server, &ctx, &params.uri).await {
                    Ok(Some(found)) => {
                        let (kind, comp_id, meta) = found.kind_id_meta();
                        if policy_hides(shared, &ctx, kind, comp_id, meta) {
                            return error_response_for(
                                id,
                                &W::VERSION,
                                &McpError::resource_not_found(params.uri),
                            );
                        }
                        if let Err(e) = enforce_declared_scopes(&ctx, meta) {
                            return error_response_for(id, &W::VERSION, &e);
                        }
                    }
                    Ok(None) => {
                        if shared.visibility.is_some() {
                            return error_response_for(
                                id,
                                &W::VERSION,
                                &McpError::resource_not_found(params.uri),
                            );
                        }
                    }
                    Err(e) => return error_response_for(id, &W::VERSION, &e),
                }
                let fut = router
                    .dispatch_read_resource(
                        server,
                        ReadResourceContext::new(ctx.clone())
                            .with_client(handle.clone())
                            .with_progress(progress_reporter::<W>(req, &ctx))
                            .with_log(log_sender::<W>(&ctx, router.has_logging())),
                        params,
                    )
                    .map(|f| {
                        async move {
                            let mut read = f.await?;
                            // "Servers MUST NOT return an empty `contents` array
                            // for a non-existent resource": an empty read is a
                            // missing one.
                            if read.contents.is_empty() {
                                return Err(McpError::resource_not_found(uri));
                            }
                            if retried {
                                *neutral::Cacheable::cache_policy_mut(&mut read) =
                                    Some(neutral::CachePolicy::NO_CACHE);
                            }
                            Ok(read)
                        }
                        .boxed()
                    });
                let fut = with_cache_default(
                    fut,
                    shared.cache.resources_read,
                    shared.visibility.is_some() || ctx.identity.is_authenticated(),
                );
                finish_mrtr::<_, W::ReadResource>(
                    id,
                    MrtrTurn {
                        req,
                        identity: &ctx.identity,
                        version: &W::VERSION,
                        handle: &handle,
                        sealer,
                        mrtr_enabled: W::MRTR,
                    },
                    fut,
                )
                .await
            })
            .await
        }
        methods::request::PROMPTS_LIST => {
            let clamp = shared.visibility.is_some() || ctx.identity.is_authenticated();
            let fut = router.dispatch_list_prompts(
                server,
                ListPromptsContext::new(list_context(&ctx, shared.cache.prompts_list, clamp)),
                list_params,
            );
            let fut = with_visibility(fut, shared, &ctx, visibility::filter_prompts);
            let fut = with_cache_default(fut, shared.cache.prompts_list, clamp);
            finish::<_, W::ListPrompts>(id, method, &W::VERSION, fut).await
        }
        methods::request::PROMPTS_GET => {
            Box::pin(async {
                if !router.has_prompts() {
                    return error_response_for(
                        id,
                        &W::VERSION,
                        &McpError::method_not_found(method),
                    );
                }
                let params = match parse_get_prompt_params(req.params.as_ref()) {
                    Ok(p) => p,
                    Err(e) => return error_response_for(id, &W::VERSION, &e),
                };
                let looked_up = match router.dispatch_lookup_prompt(
                    server.clone(),
                    ListPromptsContext::new(ctx.clone()),
                    params.name.clone(),
                ) {
                    Some(fut) => match fut.await {
                        Ok(p) => p,
                        Err(e) => return error_response_for(id, &W::VERSION, &e),
                    },
                    None => None,
                };
                match looked_up {
                    Some(prompt) => {
                        if policy_hides(
                            shared,
                            &ctx,
                            ComponentKind::Prompt,
                            &prompt.name,
                            &prompt.meta,
                        ) {
                            return error_response_for(
                                id,
                                &W::VERSION,
                                &McpError::invalid_params(format!(
                                    "unknown prompt: {}",
                                    params.name
                                )),
                            );
                        }
                        // Found and visible: telemetry may name it, whatever happens next.
                        if let Some(found) =
                            ctx.extensions.get::<turbomcp_service::spi::TargetFound>()
                        {
                            found.set();
                        }
                        if let Err(e) = enforce_declared_scopes(&ctx, &prompt.meta) {
                            return error_response_for(id, &W::VERSION, &e);
                        }
                    }
                    None => {
                        if shared.visibility.is_some() {
                            return error_response_for(
                                id,
                                &W::VERSION,
                                &McpError::invalid_params(format!(
                                    "unknown prompt: {}",
                                    params.name
                                )),
                            );
                        }
                    }
                }
                let handle = match mrtr_handle::<W>(req, &ctx, shared).await {
                    Ok(h) => h,
                    Err(e) => return error_response_for(id, &W::VERSION, &e),
                };
                let fut = router.dispatch_get_prompt(
                    server,
                    GetPromptContext::new(ctx.clone())
                        .with_client(handle.clone())
                        .with_progress(progress_reporter::<W>(req, &ctx))
                        .with_log(log_sender::<W>(&ctx, router.has_logging())),
                    params,
                );
                finish_mrtr::<_, W::GetPrompt>(
                    id,
                    MrtrTurn {
                        req,
                        identity: &ctx.identity,
                        version: &W::VERSION,
                        handle: &handle,
                        sealer,
                        mrtr_enabled: W::MRTR,
                    },
                    fut,
                )
                .await
            })
            .await
        }
        methods::request::COMPLETION_COMPLETE => {
            Box::pin(async {
                // An unadvertised capability is `-32601` before anything else is
                // looked at, whatever the request names or carries.
                if !router.has_completions() {
                    return error_response_for(
                        id,
                        &W::VERSION,
                        &McpError::method_not_found(method),
                    );
                }
                let params = match parse_complete_params(req.params.as_ref()) {
                    Ok(p) => p,
                    Err(e) => return error_response_for(id, &W::VERSION, &e),
                };
                // Completion is reachability-bearing like every other method that
                // names a component: autocompleting a hidden prompt's arguments
                // discloses that it exists, and its values. Hidden means
                // indistinguishable from absent, so this answers exactly what an
                // unknown ref would — the same refusal `prompts/get` gives above.
                // A reference kind this build cannot resolve to a component cannot
                // be visibility-checked, so it is refused rather than waved
                // through — the same answer `parse_complete_params` gives an
                // unknown `ref` type, which is the only way to reach it.
                match completion_refusal(shared, router, &server, &ctx, &params.reference).await {
                    Ok(None) => {}
                    Ok(Some(refusal)) | Err(refusal) => {
                        return error_response_for(id, &W::VERSION, &refusal);
                    }
                }
                let fut = router.dispatch_complete(server, CompleteContext::new(ctx), params);
                finish::<_, W::Complete>(id, method, &W::VERSION, fut).await
            })
            .await
        }
        _ => unreachable!("dispatch_capability called with an unrouted method"),
    }
}

/// Resolved `tools/call` inputs passed from [`prepare_tool`] into [`call_prepared_tool`].
pub(super) struct PreparedToolCall {
    pub(super) id: RequestId,
    pub(super) params: neutral::CallToolParams,
    pub(super) tool: Arc<neutral::Tool>,
}

/// Run a `tools/call` whose tool [`prepare_tool`] already resolved and whose
/// arguments it already validated.
pub(super) async fn call_prepared_tool<S: McpServerCore, W: WireFamily>(
    server: S,
    router: &MethodRouter<S>,
    req: &JsonRpcRequest,
    ctx: &RequestContext,
    shared: &Shared,
    call: PreparedToolCall,
) -> JsonRpcMessage {
    let PreparedToolCall { id, params, tool } = call;
    // A deferred tool (`#[tool(task, defer_task)]`) runs here first, and
    // becomes a task when its handler says so, if the client declared an
    // extension that can take it then.
    let augmenters = if W::VERSION.is_stateless() && tool.deferred_task {
        super::augment::declared_augmenters(&shared.extensions, ctx)
    } else {
        Vec::new()
    };
    // On 2026-07-28 a call reaches inline execution only once every
    // call-augmenting extension has passed on it, so a tool that can only run
    // as a task has nowhere to go.
    if W::VERSION.is_stateless()
        && tool.task_support == Some(neutral::TaskSupport::Required)
        && augmenters.is_empty()
    {
        return super::task_required_refusal(shared, ctx, id, &tool.name);
    }
    let sealer = &shared.sealer;
    let ctx = ctx.clone();
    let mut handle = match mrtr_handle::<W>(req, &ctx, shared).await {
        Ok(h) => h,
        Err(e) => return error_response_for(id, &W::VERSION, &e),
    };
    let mut call_ctx = ctx.clone();
    let mut progress = progress_reporter::<W>(req, &ctx);
    let mut task = TaskHandle::disabled();
    let mut deferral = None;
    if !augmenters.is_empty() {
        let slot = TaskSlot::default();
        let (starter, start) = TaskStarter::new();
        // Its own token: once the call is a task, cancelling the request that
        // started it must not stop it.
        call_ctx.cancellation = CancellationToken::new();
        task = TaskHandle::deferred(slot.clone(), starter);
        handle = handle.until_task(slot.clone());
        progress = progress.until_task(task.clone());
        deferral = Some(super::augment::Deferral {
            slot,
            start,
            cancel: call_ctx.cancellation.clone(),
            extensions: augmenters,
        });
    }
    let fut = router.dispatch_call_tool(
        server,
        CallToolContext::new(call_ctx)
            .with_client(handle.clone())
            .with_progress(progress)
            .with_log(log_sender::<W>(&ctx, router.has_logging()))
            .with_task(task),
        params,
    );
    let validators = shared.validators.clone();
    let deferred_tool = Arc::clone(&tool);
    let fut = fut.map(
        |fut| -> BoxFuture<'static, McpResult<neutral::CallToolResult>> {
            Box::pin(async move {
                let result = match fut.await {
                    // On the stateful revisions there is no code a client
                    // could act on (capabilities are fixed at `initialize`),
                    // so a tool that needs one the client lacks reports it as
                    // a tool failure the model can read and route around.
                    Err(e) if !W::MRTR => {
                        let McpErrorKind::MissingRequiredCapability(capability) = e.kind() else {
                            return Err(e);
                        };
                        return Ok(crate::response::tool_error(
                            &e,
                            format!(
                                "this tool needs the client capability `{capability}`, \
                                 which the client did not declare"
                            ),
                        ));
                    }
                    result => result?,
                };
                validators.output(tool.output_schema.as_ref(), result)
            })
        },
    );
    let fut = match (deferral, fut) {
        (Some(deferral), Some(call)) => {
            match super::augment::run_deferred(call, deferral, req, &ctx, shared, &deferred_tool)
                .await
            {
                super::augment::Deferred::Started(response) => return response,
                super::augment::Deferred::Finished(result) => {
                    Some(Box::pin(std::future::ready(result)) as super::augment::CallFuture)
                }
            }
        }
        (_, fut) => fut,
    };
    finish_mrtr::<_, W::CallTool>(
        id,
        MrtrTurn {
            req,
            identity: &ctx.identity,
            version: &W::VERSION,
            handle: &handle,
            sealer,
            mrtr_enabled: W::MRTR,
        },
        fut,
    )
    .await
}

// Bind state to the operation as well as the principal. Canonical object
// ordering permits intermediaries to reorder JSON properties between rounds.
pub(super) async fn prepare_tool<S: McpServerCore, W: WireFamily>(
    server: &S,
    router: &MethodRouter<S>,
    req: &JsonRpcRequest,
    ctx: &RequestContext,
    shared: &Shared,
    id: RequestId,
) -> Result<(neutral::CallToolParams, Arc<neutral::Tool>), Box<JsonRpcMessage>> {
    if !router.has_tools() {
        return Err(Box::new(error_response_for(
            id,
            &W::VERSION,
            &McpError::method_not_found(methods::request::TOOLS_CALL),
        )));
    }
    if W::MRTR {
        validate_mrtr_envelope(req).map_err(|e| error_response_for(id.clone(), &W::VERSION, &e))?;
    }
    let params = parse_call_tool_params(req.params.as_ref())
        .map_err(|e| error_response_for(id.clone(), &W::VERSION, &e))?;
    let tool = match router.dispatch_lookup_tool(
        server.clone(),
        ListToolsContext::new(ctx.clone()),
        params.name.clone(),
    ) {
        Some(fut) => fut
            .await
            .map_err(|e| error_response_for(id.clone(), &W::VERSION, &e))?,
        None => None,
    };
    // "Protocol Errors: Standard JSON-RPC errors for issues like unknown
    // tools", with `-32602 Unknown tool: …` as the spec's own example. The
    // distinction is not cosmetic: a `CallToolResult { isError }` is the
    // channel a model is *meant* to read and self-correct from, and a name it
    // cannot invent its way out of does not belong there. A hidden tool
    // answers identically, so visibility stays indistinguishable from absence.
    let unknown = || {
        error_response_for(
            id.clone(),
            &W::VERSION,
            &McpError::invalid_params(format!("unknown tool: {}", params.name)),
        )
    };
    let tool = tool.ok_or_else(unknown)?;
    if shared.visibility.as_ref().is_some_and(|policy| {
        !policy.is_visible(&VisibleComponent {
            kind: ComponentKind::Tool,
            id: &tool.name,
            meta: &tool.meta,
            request: ctx,
        })
    }) {
        return Err(Box::new(unknown()));
    }
    if !shared.extensions.is_empty()
        && let Err(e) = extension::authorize_tool_call(&shared.extensions, &W::VERSION, &tool, ctx)
    {
        return Err(Box::new(error_response_for(id, &W::VERSION, &e)));
    }
    // Found and visible: telemetry may name it, whatever happens next.
    if let Some(found) = ctx.extensions.get::<turbomcp_service::spi::TargetFound>() {
        found.set();
    }
    // Declared scopes are checked here, before any path can act on the call:
    // a task-augmented call refused inside its handler would already have
    // answered `CreateTaskResult`, so its caller would get a failed task
    // instead of the step-up challenge. (`#[tool(scopes(…))]` also guards the
    // handler itself, for callers that reach it without a dispatcher.)
    let required: Vec<&str> = crate::visibility::declared_scopes(&tool.meta).collect();
    if !ctx.has_scopes(&required) {
        let refusal = crate::router::scope_refusal(
            ctx.extensions.get::<turbomcp_service::ScopeChallenge>(),
            required.into_iter().map(String::from).collect(),
        );
        return Err(Box::new(ok_value(id, &W::CallTool::from(refusal))));
    }
    let prepared = shared
        .validators
        .prepare_tool(&tool)
        .map_err(|e| error_response_for(id.clone(), &W::VERSION, &e))?;
    check_header_mirrors_with(
        &prepared.headers,
        ctx.extensions.get::<ObservedHeaders>(),
        &params,
    )
    .map_err(|e| error_response_for(id.clone(), &W::VERSION, &e))?;
    // The request's own `arguments`, borrowed: the parsed params hold a copy,
    // and cloning it again per call only to validate was waste. Anything but
    // an object (absent, `null`) is validated as the parsed params read it.
    // For optional `x-mcp-header` properties, strip explicit `null` values
    // before schema validation so omitted optional mirrored arguments validate
    // cleanly against non-nullable property schemas.
    let parsed;
    let stripped;
    let raw_arguments = match req.params.as_ref().and_then(|p| p.get("arguments")) {
        Some(raw @ Value::Object(_)) => raw,
        _ if params.arguments.is_empty() => &*EMPTY_ARGUMENTS,
        _ => {
            parsed = Value::Object(params.arguments.clone());
            &parsed
        }
    };
    let arguments = match strip_optional_null_header_args(&prepared.headers, raw_arguments) {
        Some(cleaned) => {
            stripped = cleaned;
            &stripped
        }
        None => raw_arguments,
    };
    prepared.validate(arguments).map_err(|e| match e.kind() {
        // Arguments that miss the schema are a tool execution error the
        // model can read and correct (tools.mdx: "Input validation errors").
        McpErrorKind::InvalidParams => ok_value(
            id.clone(),
            &W::CallTool::from(crate::response::tool_error(&e, e.to_string())),
        ),
        // A schema that does not compile is the server's bug. Reported as a
        // tool result, the model would retry different arguments forever
        // and the operator would see nothing.
        _ => error_response_for(id.clone(), &W::VERSION, &e),
    })?;
    Ok((params, tool))
}

/// What a `tools/call` without `arguments` is validated as.
static EMPTY_ARGUMENTS: std::sync::LazyLock<Value> =
    std::sync::LazyLock::new(|| Value::Object(Map::new()));

/// Strip `Value::Null` entries for optional top-level `x-mcp-header` properties
/// so omitted optional header-mirrored arguments do not fail schema validation.
/// Returns `None` when no stripping is needed (O(1), zero allocation on the hot path).
fn strip_optional_null_header_args(
    headers: &crate::catalog::HeaderSchemaMeta,
    arguments: &Value,
) -> Option<Value> {
    if headers.optional_top_level.is_empty() {
        return None;
    }
    let args = arguments.as_object()?;
    let needs_strip = headers
        .optional_top_level
        .iter()
        .any(|key| args.get(key).is_some_and(Value::is_null));
    if !needs_strip {
        return None;
    }
    let mut cleaned = args.clone();
    for key in headers.optional_top_level.iter() {
        if cleaned.get(key).is_some_and(Value::is_null) {
            cleaned.remove(key);
        }
    }
    Some(Value::Object(cleaned))
}

/// A digest of the request a `requestState` belongs to: "the method name and a
/// digest of its salient parameters". The params are RFC 8785 canonical JSON,
/// so a retry an intermediary or a client re-encoded (keys reordered, `1`
/// written back as `1.0`, a string escaped differently) still matches; sorting
/// keys alone left a retry carrying `1.0` failing verification forever.
pub(crate) fn request_binding(req: &JsonRpcRequest) -> String {
    let mut params = req.params.clone().unwrap_or(Value::Null);
    if let Some(map) = params.as_object_mut() {
        for key in ["_meta", "requestState", "inputResponses"] {
            map.remove(key);
        }
    }
    use sha2::{Digest, Sha256};
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let tuple = serde_json::json!([req.method.as_str(), params]);
    let encoded = serde_json_canonicalizer::to_vec(&tuple)
        .or_else(|_| serde_json::to_vec(&tuple))
        .unwrap_or_default();
    let digest = Sha256::digest(encoded);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 0xf)]));
    }
    hex
}

// ---- MRTR (SEP-2322) -----------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawMrtrFields {
    #[serde(rename = "inputResponses", default)]
    input_responses: Option<BTreeMap<String, Value>>,
    #[serde(rename = "requestState", default)]
    request_state: Option<String>,
}

/// Build the request's [`ClientHandle`]: on the draft, an MRTR coordinator
/// seeded with the retry's `inputResponses` and verified `requestState`
/// (verification failure rejects the request before the handler runs — the
/// blob is attacker-controlled); on the legacy family, an inline-bidi handle
/// bound to the request's session.
fn validate_mrtr_envelope(req: &JsonRpcRequest) -> McpResult<()> {
    if let Some(responses) = req.params.as_ref().and_then(|p| p.get("inputResponses"))
        && !responses
            .as_object()
            .is_some_and(|map| map.values().all(Value::is_object))
    {
        return Err(McpError::invalid_params(
            "inputResponses must map input keys to response objects",
        ));
    }
    if req
        .params
        .as_ref()
        .and_then(|p| p.get("requestState"))
        .is_some_and(|state| !state.is_string())
    {
        return Err(McpError::invalid_params("requestState must be a string"));
    }
    Ok(())
}

async fn mrtr_handle<W: WireFamily>(
    req: &JsonRpcRequest,
    ctx: &RequestContext,
    shared: &Shared,
) -> Result<ClientHandle, McpError> {
    let pending = &shared.pending;
    if !W::MRTR {
        // The legacy session gate ran before dispatch, so the session id is
        // present on this path; its absence means no client channel.
        return Ok(match ctx.extensions.get::<SessionId>() {
            Some(_) => ClientHandle::bidi(
                Route::for_request(&ctx.extensions, true),
                Arc::clone(pending),
                ctx.client_capabilities.clone(),
                W::VERSION,
            ),
            None => ClientHandle::unavailable("no session for inline bidirectional requests"),
        });
    }
    validate_mrtr_envelope(req)?;
    let fields: RawMrtrFields = req
        .params
        .as_ref()
        .map(RawMrtrFields::deserialize)
        .transpose()
        .map_err(|e| McpError::invalid_params(format!("invalid MRTR fields: {e}")))?
        .unwrap_or_default();
    let state_in = match &fields.request_state {
        Some(token) => {
            let opened = shared.sealer.open_state(
                &request_binding(req),
                ctx.identity.principal_key().as_deref(),
                token,
            )?;
            // At most once, when the server asked for it: checked only once
            // the state has proved itself the caller's, so a stolen one
            // can't spend the owner's.
            if let Some(redeemer) = &shared.redeemer {
                let id = opened.id.as_deref().ok_or_else(rejected_state)?;
                if !redeemer.redeem(id, opened.expires).await? {
                    return Err(rejected_state());
                }
            }
            Some(opened.data)
        }
        None => None,
    };
    Ok(ClientHandle::mrtr(
        Route::for_request(&ctx.extensions, false),
        ctx.client_capabilities.clone(),
        fields.input_responses.unwrap_or_default(),
        state_in,
        shared.strict_elicitation_keys,
    ))
}

/// Everything [`finish_mrtr`] needs about the *request* it is completing, as
/// one value (the alternative trips clippy's argument limit).
pub(super) struct MrtrTurn<'a> {
    /// The originating request: its method names the error, and its digest
    /// binds the sealed state (computed only when a state is sealed).
    pub(super) req: &'a JsonRpcRequest,
    /// The caller, whose principal is bound into any sealed `requestState`.
    pub(super) identity: &'a turbomcp_core::Identity,
    /// The wire family's version, for the version-split error codes.
    pub(super) version: &'a ProtocolVersion,
    /// The handler's client channel: what it recorded, what it stashed.
    pub(super) handle: &'a ClientHandle,
    pub(super) sealer: &'a StateSealer,
    /// Whether this wire answers `InputRequiredResult` at all (legacy uses
    /// inline bidi, so a sentinel there is a leak, not a turn).
    pub(super) mrtr_enabled: bool,
}

/// [`finish`], plus MRTR-abort interception: when the handler bailed with the
/// [`McpErrorKind::InputRequired`](turbomcp_core::McpErrorKind::InputRequired) sentinel on an MRTR-capable wire, answer an
/// `InputRequiredResult` carrying the recorded input requests and the signed
/// outbound `requestState` (the spec's MUST: at least one of the two).
async fn finish_mrtr<N, WIRE>(
    id: RequestId,
    turn: MrtrTurn<'_>,
    fut: Option<BoxFuture<'static, Result<N, McpError>>>,
) -> JsonRpcMessage
where
    WIRE: Serialize + From<N>,
{
    let MrtrTurn {
        req,
        identity,
        version,
        handle,
        sealer,
        mrtr_enabled,
    } = turn;
    let Some(f) = fut else {
        return error_response_for(
            id,
            version,
            &McpError::method_not_found(req.method.as_str()),
        );
    };
    let outcome = f.await;
    // The handle, not the error, says whether the handler asked the client
    // for input. Code that adds context to errors
    // (`.map_err(|e| McpError::internal(format!("elicit: {e}")))?`), `anyhow`,
    // or a `#[tool]` turning the error into an `isError` result, all hid the
    // sentinel, and the client got a failure instead of the questions the
    // handle had already collected. A handler that swallows the abort and
    // returns anyway still gets the questions asked: it cannot have the
    // answers yet.
    if mrtr_enabled && handle.aborted() {
        let collected = handle.collected();
        let state_out = handle.state_out();
        let mut result = Map::new();
        result.insert(
            "resultType".to_owned(),
            serde_json::json!(neutral::result_type::INPUT_REQUIRED),
        );
        if !collected.is_empty() {
            result.insert(
                "inputRequests".to_owned(),
                Value::Object(collected.into_iter().collect()),
            );
        }
        if let Some(data) = state_out {
            let subject = identity.principal_key();
            match sealer.seal(&request_binding(req), subject.as_deref(), &data) {
                Ok(token) => {
                    result.insert("requestState".to_owned(), serde_json::json!(token));
                }
                Err(e) => return error_response_for(id, version, &e),
            }
        }
        return JsonRpcResponse::success(id, Value::Object(result)).into();
    }
    match outcome {
        Ok(result) => ok_value(id, &WIRE::from(result)),
        // The sentinel with no abort behind it: a handler returned it by hand.
        Err(e) if mrtr_enabled && e.is_input_required() => error_response_for(
            id,
            version,
            &McpError::internal("MRTR abort recorded no input requests"),
        ),
        Err(e) => error_response_for(id, version, &e),
    }
}

/// Build the request's [`LogSender`]: live when the server enabled `logging`
/// AND the client opted in (the context's `log_level` carries the opt-in from
/// either the draft `_meta` key or the legacy session's `setLevel`). Routing
/// mirrors [`progress_reporter`].
fn log_sender<W: WireFamily>(ctx: &RequestContext, logging_enabled: bool) -> LogSender {
    let Some(min) = ctx.log_level.filter(|_| logging_enabled) else {
        return LogSender::disabled();
    };
    LogSender::new(min, Route::for_request(&ctx.extensions, !W::MRTR))
}

/// Build the request's [`ProgressReporter`]: live when the request carried a
/// `_meta.progressToken` (string or integer per the progress spec — anything
/// else is treated as absent, with a warning), inert otherwise. Notifications
/// route to the request's own stream; the legacy family may fall back to the
/// session `GET` stream, the draft never does.
pub(super) fn progress_reporter<W: WireFamily>(
    req: &JsonRpcRequest,
    ctx: &RequestContext,
) -> ProgressReporter {
    let token = req
        .params
        .as_ref()
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(meta::keys::PROGRESS_TOKEN));
    let Some(token) = token else {
        return ProgressReporter::disabled();
    };
    if !(token.is_string() || token.is_i64() || token.is_u64()) {
        tracing::warn!("progressToken must be a string or integer; ignored");
        return ProgressReporter::disabled();
    }
    // Every notification echoes the token, so a megabyte token costs a
    // megabyte per report.
    if token
        .as_str()
        .is_some_and(|t| t.len() > turbomcp_core::budget::MAX_NAME_BYTES)
    {
        tracing::warn!(
            "progressToken is longer than {} bytes; ignored",
            turbomcp_core::budget::MAX_NAME_BYTES
        );
        return ProgressReporter::disabled();
    }
    ProgressReporter::new(token.clone(), Route::for_request(&ctx.extensions, !W::MRTR))
}

#[cfg(test)]
mod header_mirror_tests {
    use super::*;
    use serde_json::json;

    /// A tool whose `inputSchema` annotates a nested property and a renamed
    /// one, next to an unannotated argument that shares the renamed header's
    /// name.
    fn tool() -> neutral::Tool {
        neutral::Tool::new(
            "route",
            json!({
                "type": "object",
                "properties": {
                    "cfg": {
                        "type": "object",
                        "properties": { "region": { "type": "string", "x-mcp-header": "Region" } }
                    },
                    "target_zone": { "type": "string", "x-mcp-header": "Zone" },
                    "zone": { "type": "string" },
                    "count": { "type": "integer", "x-mcp-header": "Count" }
                }
            }),
        )
    }

    fn check(arguments: Value, observed: Value) -> McpResult<()> {
        let params = neutral::CallToolParams::new(
            "route",
            arguments.as_object().cloned().unwrap_or_default(),
        );
        let observed = ObservedHeaders(
            observed
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().map(str::to_owned)))
                .collect(),
        );
        check_header_mirrors(Some(&observed), &params, &tool())
    }

    #[test]
    fn a_nested_mirror_is_checked_against_the_nested_value() {
        let args = json!({ "cfg": { "region": "us-east" } });
        assert!(check(args.clone(), json!({ "region": "us-east" })).is_ok());
        // The split-brain the rule exists for: routed as eu-west, run as us-east.
        assert!(check(args, json!({ "region": "eu-west" })).is_err());
    }

    /// The header mirrors the property its annotation is on, not whichever
    /// argument happens to share the header's name.
    #[test]
    fn a_renamed_mirror_is_checked_against_its_own_property() {
        let args = json!({ "target_zone": "a", "zone": "b" });
        assert!(check(args.clone(), json!({ "zone": "a" })).is_ok());
        assert!(check(args, json!({ "zone": "b" })).is_err());
    }

    #[test]
    fn missing_extra_and_unreadable_mirrors_are_mismatches() {
        let args = json!({ "target_zone": "a" });
        assert!(check(args.clone(), json!({})).is_err(), "missing");
        assert!(
            check(json!({}), json!({ "zone": "a" })).is_err(),
            "no body value"
        );
        assert!(
            check(args, json!({ "zone": null })).is_err(),
            "invalid characters"
        );
        // A header the tool doesn't declare is someone else's business.
        assert!(check(json!({}), json!({ "trace": "x" })).is_ok());
    }

    /// The spec's table: a `null` value means the client omits the header and
    /// the server doesn't expect it; a header sent anyway mirrors nothing.
    #[test]
    fn a_null_value_has_no_header() {
        assert!(check(json!({ "target_zone": null }), json!({})).is_ok());
        assert!(check(json!({ "cfg": { "region": null } }), json!({})).is_ok());
        assert!(check(json!({ "target_zone": null }), json!({ "zone": "a" })).is_err());
    }

    #[test]
    fn a_base64_mirror_is_decoded_first() {
        let args = json!({ "target_zone": "Hello, 世界" });
        assert!(check(args, json!({ "zone": "=?base64?SGVsbG8sIOS4lueVjA==?=" })).is_ok());
    }

    /// "Servers SHOULD compare the header value and the body value
    /// numerically rather than as strings (e.g., `42.0` and `42` are
    /// considered equal)."
    #[test]
    fn integers_compare_numerically() {
        assert!(check(json!({ "count": 42.0 }), json!({ "count": "42" })).is_ok());
        assert!(check(json!({ "count": 42 }), json!({ "count": "42.0" })).is_ok());
        assert!(check(json!({ "count": 42 }), json!({ "count": "43" })).is_err());
        assert!(check(json!({ "count": 42.5 }), json!({ "count": "42.5" })).is_err());
    }

    #[test]
    fn no_observed_headers_means_no_mirroring_in_effect() {
        let params = neutral::CallToolParams::new("route", Map::new());
        assert!(check_header_mirrors(None, &params, &tool()).is_ok());
    }

    #[test]
    fn optional_null_header_args_are_stripped_without_touching_required_ones() {
        let schema = json!({
            "type": "object",
            "required": ["req"],
            "properties": {
                "req": { "type": "string", "x-mcp-header": "Req" },
                "opt": { "type": "string", "x-mcp-header": "Opt" },
                "other": { "type": "string" }
            }
        });
        let headers = crate::catalog::HeaderSchemaMeta::from_schema(&schema);
        // No nulls: returns None without cloning.
        let no_nulls = json!({ "req": "a", "opt": "b", "other": "c" });
        assert!(strip_optional_null_header_args(&headers, &no_nulls).is_none());
        // Null optional header is stripped; null required and non-header stay.
        let with_nulls = json!({ "req": null, "opt": null, "other": null });
        let cleaned = strip_optional_null_header_args(&headers, &with_nulls).unwrap();
        assert_eq!(cleaned, json!({ "req": null, "other": null }));
    }
}
