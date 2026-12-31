//! The [`Extension`] seam: a multi-method server plugin.
//!
//! An extension owns a set of request methods (e.g. the Tasks extension's
//! `tasks/get`/`tasks/update`/`tasks/cancel`), advertises itself under
//! `capabilities.extensions[id]` (SEP-2133: in `initialize` on the stateful
//! revisions, in `server/discover` on the stateless one), and is dispatched by
//! the [`VersionDispatcher`](crate::VersionDispatcher) on the revisions it
//! speaks ([`Extension::protocol_versions`], `2026-07-28` by default) once the
//! client has declared it: per request on `2026-07-28`, in `initialize` on a
//! session. Handlers ask with
//! [`RequestContext::supports_extension`](turbomcp_core::RequestContext::supports_extension).
//!
//! A revision whose core protocol defines a method keeps it: the Tasks
//! extension speaks only `2026-07-28`, and `2025-11-25` serves its built-in
//! core Tasks instead. Registration refuses collisions. The trait is object-safe and
//! dispatched behind `Arc<dyn Extension>`, so extensions live in their own
//! crates (e.g. `turbomcp-ext-tasks`) and register via
//! [`ServerBuilder::with_extension`](crate::ServerBuilder::with_extension) /
//! [`ServerConfig::with_extension`](crate::ServerConfig::with_extension).
//!
//! The trait is the durable architectural asset; the D10 sketch's
//! `intercept_response`/`notification_topics` are folded into the real seams an
//! extension actually needs — [`dispatch`](Extension::dispatch) for its owned
//! methods, and a task-augmentation hook for `tools/call` — rather
//! than modeled as standalone trait methods with no consumer.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::Value;
use turbomcp_core::{
    CancellationToken, JsonRpcError, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse,
    RequestContext,
};

use turbomcp_core::ProtocolVersion;
use turbomcp_protocol::methods::request;
use turbomcp_protocol::neutral;

use crate::task_handle::{TaskLink, TaskSlot};

/// One inbound request routed to an [`Extension`]. The dispatcher has already
/// version-gated it to the modern path and verified the client declared the
/// extension capability, so a handler can trust both.
#[non_exhaustive]
#[derive(Debug)]
pub struct ExtensionRequest {
    /// The raw JSON-RPC request; its method is one of [`Extension::methods`].
    pub request: JsonRpcRequest,
    /// The per-request context (version, identity, client capabilities, …).
    /// Its `extensions` carry the transport's facts, including the
    /// [`Peer`](turbomcp_service::Peer) an extension pushes notifications to.
    pub context: RequestContext,
}

impl ExtensionRequest {
    /// Build a request for an extension. The dispatcher constructs these; the
    /// constructor exists for tests and for callers driving an extension
    /// directly.
    #[must_use]
    pub fn new(request: JsonRpcRequest, context: RequestContext) -> Self {
        Self { request, context }
    }
}

/// The underlying `tools/call`, prepared for an extension to run as a task.
///
/// The dispatcher builds the call's handler future (with the task's
/// cancellation token already wired into its context) and hands it over. An
/// extension that decides to taskify the call reads [`cancel_token`] (to drive
/// `tasks/cancel`), registers the task, attaches a [`TaskLink`] to it (so the
/// handler's `ctx.task`, `ctx.progress` and mid-task client input reach the
/// task), and spawns [`run`] in the background; the future resolves to the
/// wire `CallToolResult` JSON on success, or the JSON-RPC error the call
/// would have answered with.
///
/// [`cancel_token`]: CallRunner::cancel_token
/// [`run`]: CallRunner::run
pub struct CallRunner {
    future: BoxFuture<'static, Result<Value, JsonRpcError>>,
    cancel: CancellationToken,
    task: TaskSlot,
    grace: Option<std::time::Duration>,
}

impl core::fmt::Debug for CallRunner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CallRunner")
            .field("cancelled", &self.cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl CallRunner {
    /// Wrap a prepared call future and the cancellation token wired into it.
    /// (Constructed by the dispatcher; extensions consume one via
    /// [`CallAugmentRequest`].)
    #[must_use]
    pub fn new(
        future: BoxFuture<'static, Result<Value, JsonRpcError>>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            future,
            cancel,
            task: TaskSlot::default(),
            grace: Some(crate::config::DEFAULT_CANCELLATION_GRACE),
        }
    }

    /// The server's cancellation grace, for the call it prepares.
    #[must_use]
    pub(crate) fn with_cancellation_grace(mut self, grace: Option<std::time::Duration>) -> Self {
        self.grace = grace;
        self
    }

    /// How long the call's handler has to stop its own way once its token
    /// fires, as the server gives every handler (see
    /// [`ServerConfig::with_cancellation_grace`](crate::ServerConfig::with_cancellation_grace);
    /// zero under [`Cancellation::Abort`](crate::Cancellation::Abort)). Hand
    /// it to [`TaskWork::with_cancellation_grace`](crate::TaskWork::with_cancellation_grace).
    #[must_use]
    pub fn cancellation_grace(&self) -> Option<std::time::Duration> {
        self.grace
    }

    /// Share the slot already wired into the call's context.
    #[must_use]
    pub(crate) fn with_task_slot(mut self, slot: TaskSlot) -> Self {
        self.task = slot;
        self
    }

    /// Bind the call to the task it now runs as. Call **before** spawning
    /// [`run`](Self::run); a second attach is a no-op (first wins).
    pub fn attach_task(&self, link: TaskLink) {
        let _ = self.task.set(link);
    }

    /// The cancellation token wired into the call — fire it from `tasks/cancel`
    /// (or a TTL purge) to ask the handler to stop.
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Drive the underlying call to completion. The result is the wire
    /// `CallToolResult` JSON (a tool-level `isError: true` is still `Ok` — that
    /// is a `completed` task, not a `failed` one) or the JSON-RPC error.
    ///
    /// # Errors
    /// The JSON-RPC error the call ended with.
    pub async fn run(self) -> Result<Value, JsonRpcError> {
        self.future.await
    }
}

/// A `tools/call` offered to a call-augmenting [`Extension`]. The dispatcher
/// only constructs this for clients that declared the extension capability, so
/// returning a `CreateTaskResult` honors SEP-2663's "MUST NOT task a
/// non-declaring client".
#[non_exhaustive]
#[derive(Debug)]
pub struct CallAugmentRequest {
    /// The `tools/call` request.
    pub request: JsonRpcRequest,
    /// The per-request context. Its `extensions` carry the
    /// [`Peer`](turbomcp_service::Peer) for pushing `notifications/tasks`.
    pub context: RequestContext,
    /// The prepared underlying call (spawn it if you take over the request).
    pub run: CallRunner,
    /// The tool being called, as the server lists it: its `task_support`
    /// says whether it may (or must) run as a task.
    pub tool: std::sync::Arc<turbomcp_protocol::neutral::Tool>,
}

/// The result of offering a `subscriptions/listen` request to an extension
/// (SEP-2663 task-status notifications ride this stream).
#[derive(Debug)]
#[non_exhaustive]
pub enum SubscribeOutcome {
    /// The listen request doesn't reference this extension's notifications.
    NotApplicable,
    /// The request targets the extension but the client didn't declare its
    /// capability → the dispatcher answers `-32021` (Missing Required Client
    /// Capability), per SEP-2663.
    MissingCapability,
    /// The request targets the extension but its subscription filter is
    /// malformed → the dispatcher answers `-32602` (Invalid Params).
    InvalidParams(String),
    /// The extension agreed; the returned object is merged into the
    /// acknowledgement's `notifications` (echoing the filters the server
    /// agreed to honor) and handed back to
    /// [`Extension::activate`] once the acknowledgement is queued.
    Subscribed(Value),
}

/// A multi-method server extension.
///
/// An extension bundles a cohesive feature that lives outside the core protocol
/// surface — owning its own wire types and request methods — and plugs into the
/// dispatcher without the core needing to know about it. The Tasks
/// extension (`io.modelcontextprotocol/tasks`, SEP-2663) is the reference
/// implementation; see `turbomcp-ext-tasks`.
#[async_trait]
pub trait Extension: Send + Sync + 'static {
    /// The stable extension identifier, e.g. `io.modelcontextprotocol/tasks`.
    /// Used as the key under `server/discover` `capabilities.extensions` and as
    /// the per-request capability a client must declare to use the extension.
    fn id(&self) -> &'static str;

    /// The settings object advertised under `capabilities.extensions[id]`.
    /// Defaults to an empty object — "supported, with no settings".
    fn settings(&self) -> Value {
        Value::Object(serde_json::Map::new())
    }

    /// The request methods this extension owns. On the revisions it speaks
    /// ([`protocol_versions`](Extension::protocol_versions)) the dispatcher
    /// routes these to [`dispatch`](Extension::dispatch); a client that has
    /// not declared the extension gets Missing Required Client Capability
    /// (`-32021`; `-32602` on the stateful revisions) naming it, so it can
    /// declare and retry. None may be a method the core protocol defines on
    /// those revisions, nor one another extension claims there.
    fn methods(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether a client must declare this extension's capability before the
    /// dispatcher routes its [`methods`](Extension::methods) or consults
    /// [`read_resource`](Extension::read_resource).
    ///
    /// Defaults to `true` (SEP-2663 Tasks requires client declaration).
    /// Extensions whose client declaration is optional or whose URI gate must
    /// inspect non-declaring callers (e.g. Skills, Events, Apps) override this
    /// to `false`.
    fn requires_client_declaration(&self) -> bool {
        true
    }

    /// Authorize a `tools/call` for `tool` before execution.
    ///
    /// Invoked inside the dispatcher's tool preparation path for every
    /// extension speaking the request's protocol revision, allowing extensions
    /// such as Apps to reject app-only tools called by non-declaring clients.
    /// Defaults to `Ok(())`.
    ///
    /// # Errors
    /// Return an [`McpError`](turbomcp_core::McpError) to refuse the call
    /// before the tool handler runs.
    fn authorize_tool_call(
        &self,
        _tool: &neutral::Tool,
        _context: &RequestContext,
    ) -> Result<(), turbomcp_core::McpError> {
        Ok(())
    }

    /// Whether this extension serves `resources/read` results of its own, so
    /// the server must advertise the core `resources` capability even when no
    /// annotated resource exists. Apps contributes `ui://` resources and
    /// Skills contributes `skill://` files. Defaults to `false`.
    fn contributes_resources(&self) -> bool {
        false
    }

    /// Whether this extension's list transforms can vary by caller. When
    /// `true`, a `public` list cache policy is narrowed to `private`, exactly
    /// as for a visibility policy: a shared cache must never serve one
    /// caller's filtered/shaped list to another. Defaults to `false`.
    fn caller_specific_lists(&self) -> bool {
        false
    }

    /// The revisions this extension speaks. It is advertised only to a
    /// client on one of them (in `initialize` on the stateful revisions,
    /// SEP-2133, and in `server/discover` on the stateless one), and its
    /// methods are routed only there. Defaults to `2026-07-28`, the revision
    /// this seam began on.
    ///
    /// An extension that only shapes what the core methods carry (Apps: UI
    /// metadata on tools and resources) speaks every revision; one whose
    /// methods a revision defines itself must not claim that revision (the
    /// Tasks extension's `tasks/*` are core on `2025-11-25`).
    fn protocol_versions(&self) -> &'static [ProtocolVersion] {
        &[ProtocolVersion::V2026_07_28]
    }

    /// Handle one of the extension's [`methods`](Extension::methods) and return
    /// the JSON-RPC response. The dispatcher guarantees the request's method is
    /// one this extension declared and that the client declared the extension
    /// capability.
    async fn dispatch(&self, request: ExtensionRequest) -> JsonRpcMessage {
        let error = turbomcp_core::McpError::method_not_found(request.request.method.clone())
            .to_jsonrpc_error(&request.context.protocol_version);
        JsonRpcResponse::error(request.request.id.clone(), error).into()
    }

    /// Shape `tools/list` after core resolution and visibility, before the
    /// cache policy is finalized. Extensions may filter entries or stamp
    /// metadata (Apps' `_meta.ui`, for example). The request's cursor is
    /// supplied for context; an extension must not turn one page into a
    /// different page size.
    async fn transform_tools(
        &self,
        _tools: &mut Vec<neutral::Tool>,
        _params: &neutral::ListParams,
        _context: &RequestContext,
    ) -> Result<(), turbomcp_core::McpError> {
        Ok(())
    }

    /// Shape `resources/list`, under the same ordering and cache rules as
    /// [`transform_tools`](Extension::transform_tools).
    async fn transform_resources(
        &self,
        _resources: &mut Vec<neutral::Resource>,
        _params: &neutral::ListParams,
        _context: &RequestContext,
    ) -> Result<(), turbomcp_core::McpError> {
        Ok(())
    }

    /// Shape `resources/templates/list`, under the same ordering and cache
    /// rules as [`transform_tools`](Extension::transform_tools).
    async fn transform_resource_templates(
        &self,
        _templates: &mut Vec<neutral::ResourceTemplate>,
        _params: &neutral::ListParams,
        _context: &RequestContext,
    ) -> Result<(), turbomcp_core::McpError> {
        Ok(())
    }

    /// Serve a `resources/read` URI owned by this extension, before the core
    /// router decides the resource does not exist. Returning `Some` claims the
    /// URI: the core visibility lookup is not consulted, and the extension's
    /// own catalog policy decides. Only called for revisions the extension
    /// speaks and for clients that declared it.
    async fn read_resource(
        &self,
        _uri: &str,
        _context: &RequestContext,
    ) -> Option<Result<neutral::ReadResourceResult, turbomcp_core::McpError>> {
        None
    }

    /// Whether this extension may convert a `tools/call` into a task. A cheap
    /// pre-check: the dispatcher only prepares a [`CallRunner`] (and consults
    /// [`augment_call`](Extension::augment_call)) when this returns `true`.
    /// Defaults to `false`.
    fn augments_calls(&self) -> bool {
        false
    }

    /// Offer a `tools/call` for task augmentation (SEP-2663). Return
    /// `Some(response)` to take over the request — a `CreateTaskResult` after
    /// spawning [`CallAugmentRequest::run`] in the background — or `None` to let
    /// the dispatcher run the call normally. Only invoked for clients that
    /// declared the extension capability. Defaults to `None` (never taskify).
    async fn augment_call(&self, _request: CallAugmentRequest) -> Option<JsonRpcMessage> {
        None
    }

    /// Notification methods this extension may push on `subscriptions/listen`
    /// streams (e.g. `notifications/tasks`). Informational — surfaced for
    /// introspection; the extension itself pushes through the subscription's
    /// [`Peer`](turbomcp_service::Peer). Defaults to none.
    fn notification_topics(&self) -> &'static [&'static str] {
        &[]
    }

    /// Offer a `subscriptions/listen` request to the extension. `notifications`
    /// is the raw filter object from the request (so the extension reads its own
    /// fields, e.g. the Tasks extension's `taskIds`); `subscription_id` is the
    /// listen request's JSON-RPC id — every notification the extension later
    /// pushes on this subscription MUST carry it verbatim in
    /// `_meta["io.modelcontextprotocol/subscriptionId"]`; `client_declared` is
    /// whether the client declared this extension's capability. Returns a
    /// [`SubscribeOutcome`]; defaults to [`SubscribeOutcome::NotApplicable`].
    ///
    /// Decide here; don't start sending. "The server MUST NOT send any
    /// notification on the subscription before" its acknowledgement, which
    /// goes out after every extension has answered (another may yet refuse
    /// the listen). [`activate`](Self::activate) is when to start.
    async fn on_subscribe(
        &self,
        _peer: &turbomcp_service::Peer,
        _subscription_id: &turbomcp_core::RequestId,
        _notifications: &Value,
        _client_declared: bool,
        _context: &RequestContext,
    ) -> SubscribeOutcome {
        SubscribeOutcome::NotApplicable
    }

    /// Start sending what [`on_subscribe`](Self::on_subscribe) agreed to:
    /// `accepted` is the object it returned in
    /// [`SubscribeOutcome::Subscribed`], and the acknowledgement is already
    /// queued on `peer` ahead of anything sent from now on. `context` is the
    /// listen request's, as `on_subscribe` saw it. Defaults to nothing.
    async fn activate(
        &self,
        _peer: &turbomcp_service::Peer,
        _subscription_id: &turbomcp_core::RequestId,
        _accepted: &Value,
        _context: &RequestContext,
    ) {
    }

    /// The client ended subscription `subscription_id` on `connection`
    /// (`notifications/cancelled` naming its listen request): stop sending on
    /// it and forget it. A connection that closes is not reported here; its
    /// peer reads closed. Defaults to nothing.
    fn on_unsubscribe(
        &self,
        _connection: &turbomcp_core::ConnectionId,
        _subscription_id: &turbomcp_core::RequestId,
    ) {
    }
}

/// The request methods the core protocol defines on `version`, which no
/// extension may claim there.
fn core_methods(version: &ProtocolVersion) -> &'static [&'static str] {
    use request::*;
    const STATELESS: &[&str] = &[
        DISCOVER,
        SUBSCRIPTIONS_LISTEN,
        TOOLS_LIST,
        TOOLS_CALL,
        RESOURCES_LIST,
        RESOURCES_TEMPLATES_LIST,
        RESOURCES_READ,
        PROMPTS_LIST,
        PROMPTS_GET,
        COMPLETION_COMPLETE,
    ];
    const STATEFUL: &[&str] = &[
        INITIALIZE,
        PING,
        RESOURCES_SUBSCRIBE,
        RESOURCES_UNSUBSCRIBE,
        LOGGING_SET_LEVEL,
        TOOLS_LIST,
        TOOLS_CALL,
        RESOURCES_LIST,
        RESOURCES_TEMPLATES_LIST,
        RESOURCES_READ,
        PROMPTS_LIST,
        PROMPTS_GET,
        COMPLETION_COMPLETE,
    ];
    // `2025-11-25` is the stateful set plus core Tasks.
    const WITH_TASKS: &[&str] = &[
        INITIALIZE,
        PING,
        RESOURCES_SUBSCRIBE,
        RESOURCES_UNSUBSCRIBE,
        LOGGING_SET_LEVEL,
        TOOLS_LIST,
        TOOLS_CALL,
        RESOURCES_LIST,
        RESOURCES_TEMPLATES_LIST,
        RESOURCES_READ,
        PROMPTS_LIST,
        PROMPTS_GET,
        COMPLETION_COMPLETE,
        TASKS_LIST,
        TASKS_GET,
        TASKS_CANCEL,
        TASKS_RESULT,
    ];
    match version {
        ProtocolVersion::V2025_11_25 => WITH_TASKS,
        v if v.is_stateless() => STATELESS,
        _ => STATEFUL,
    }
}

/// Requests the server sends the client: never a method an extension serves.
const CLIENT_METHODS: [&str; 3] = [
    request::ELICITATION_CREATE,
    request::SAMPLING_CREATE_MESSAGE,
    request::ROOTS_LIST,
];

/// A server configuration that cannot serve what it declares.
///
/// Registration is configuration, so these are reported by
/// [`ServerBuilder::try_build`](crate::ServerBuilder::try_build) (and by
/// [`VersionDispatcher::try_with_config`](crate::VersionDispatcher::try_with_config)
/// when assembling a dispatcher directly) rather than discovered on a
/// request. [`ServerBuilder::build`](crate::ServerBuilder::build) remains the
/// panicking convenience wrapper.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ServerConfigError {
    /// The extension id is not a prefixed `_meta` key.
    #[error(
        "extension id `{id}` must follow the `_meta` key naming rules with a prefix \
         (`com.example/name`): extension identifiers MUST, so peers can tell vendors apart"
    )]
    InvalidExtensionId {
        /// The invalid extension id.
        id: String,
    },
    /// Two extensions registered the same id.
    #[error("extension `{id}` is registered twice")]
    DuplicateExtensionId {
        /// The id registered more than once.
        id: String,
    },
    /// The extension advertises itself on no protocol revision.
    #[error("extension `{id}` speaks no protocol revisions")]
    NoProtocolVersions {
        /// The extension with no protocol revisions.
        id: String,
    },
    /// The extension names a revision this build does not serve.
    #[error("extension `{id}` names unsupported protocol revision {version}")]
    UnsupportedProtocolVersion {
        /// The extension naming the revision.
        id: String,
        /// The revision this build does not serve.
        version: ProtocolVersion,
    },
    /// The extension names revisions, but none this server accepts.
    #[error(
        "extension `{id}` shares no protocol revision with the server (server: {server_versions:?})"
    )]
    NoSharedProtocolVersion {
        /// The extension with no revision in common.
        id: String,
        /// The revisions this server accepts.
        server_versions: Vec<ProtocolVersion>,
    },
    /// The extension's capability settings are not a JSON object.
    #[error("extension `{id}` settings must be a JSON object")]
    InvalidSettings {
        /// The extension whose settings are not a JSON object.
        id: String,
    },
    /// The extension declares an empty method name.
    #[error("extension `{id}` declares an empty method name")]
    EmptyMethod {
        /// The extension declaring an empty method.
        id: String,
    },
    /// The extension lists the same method twice.
    #[error("extension `{id}` declares `{method}` more than once")]
    DuplicateMethod {
        /// The extension declaring the method twice.
        id: String,
        /// The duplicate method.
        method: String,
    },
    /// The extension claims a method owned by the core protocol or by the
    /// client on a revision it speaks.
    #[error("extension `{id}` claims `{method}`, which the core protocol defines on {version}")]
    CoreMethodCollision {
        /// The extension claiming the method.
        id: String,
        /// The core method.
        method: String,
        /// The revision on which they collide.
        version: ProtocolVersion,
    },
    /// Two extensions claim the same method on a revision both speak.
    #[error("extensions `{first}` and `{second}` both claim `{method}` on {version}")]
    ExtensionMethodCollision {
        /// The extension registered first.
        first: String,
        /// The extension registered second.
        second: String,
        /// The method both claim.
        method: String,
        /// The revision on which they collide.
        version: ProtocolVersion,
    },
}

/// Validate every extension as one configuration, against each other and the
/// revisions this server accepts. "Last-write-wins is how plugins corrupt
/// each other": a silent first-match-wins would let an extension claiming
/// `tools/call` take over every call.
pub(crate) fn validate_extensions(
    extensions: &[Arc<dyn Extension>],
    server_versions: &[ProtocolVersion],
) -> Result<(), ServerConfigError> {
    for (index, extension) in extensions.iter().enumerate() {
        let id = extension.id();
        if !turbomcp_core::meta::is_prefixed_key(id) {
            return Err(ServerConfigError::InvalidExtensionId { id: id.to_owned() });
        }
        if extensions[..index].iter().any(|other| other.id() == id) {
            return Err(ServerConfigError::DuplicateExtensionId { id: id.to_owned() });
        }

        let versions = extension.protocol_versions();
        if versions.is_empty() {
            return Err(ServerConfigError::NoProtocolVersions { id: id.to_owned() });
        }
        for version in versions {
            if !ProtocolVersion::SUPPORTED.contains(version) {
                return Err(ServerConfigError::UnsupportedProtocolVersion {
                    id: id.to_owned(),
                    version: version.clone(),
                });
            }
        }
        if !versions
            .iter()
            .any(|version| server_versions.contains(version))
        {
            return Err(ServerConfigError::NoSharedProtocolVersion {
                id: id.to_owned(),
                server_versions: server_versions.to_vec(),
            });
        }
        if !extension.settings().is_object() {
            return Err(ServerConfigError::InvalidSettings { id: id.to_owned() });
        }

        for (method_index, method) in extension.methods().iter().enumerate() {
            if method.is_empty() {
                return Err(ServerConfigError::EmptyMethod { id: id.to_owned() });
            }
            if extension.methods()[..method_index].contains(method) {
                return Err(ServerConfigError::DuplicateMethod {
                    id: id.to_owned(),
                    method: (*method).to_owned(),
                });
            }
            for version in versions {
                if core_methods(version).contains(method) || CLIENT_METHODS.contains(method) {
                    return Err(ServerConfigError::CoreMethodCollision {
                        id: id.to_owned(),
                        method: (*method).to_owned(),
                        version: version.clone(),
                    });
                }
                if let Some(other) = extensions[..index].iter().find(|other| {
                    other.protocol_versions().contains(version) && other.methods().contains(method)
                }) {
                    return Err(ServerConfigError::ExtensionMethodCollision {
                        first: other.id().to_owned(),
                        second: id.to_owned(),
                        method: (*method).to_owned(),
                        version: version.clone(),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Whether any extension speaking `version` supplies resources of its own.
pub(crate) fn contributes_resources_for(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
) -> bool {
    extensions
        .iter()
        .any(|ext| ext.contributes_resources() && ext.protocol_versions().contains(version))
}

/// Whether any extension speaking `version` shapes lists per caller.
pub(crate) fn caller_specific_lists(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
) -> bool {
    extensions
        .iter()
        .any(|ext| ext.caller_specific_lists() && ext.protocol_versions().contains(version))
}

/// Run every speaking extension's `tools/list` transform in registration order.
pub(crate) async fn transform_tools(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
    tools: &mut Vec<neutral::Tool>,
    params: &neutral::ListParams,
    context: &RequestContext,
) -> Result<(), turbomcp_core::McpError> {
    for ext in extensions {
        if ext.protocol_versions().contains(version) {
            ext.transform_tools(tools, params, context).await?;
        }
    }
    Ok(())
}

/// Run every speaking extension's `resources/list` transform.
pub(crate) async fn transform_resources(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
    resources: &mut Vec<neutral::Resource>,
    params: &neutral::ListParams,
    context: &RequestContext,
) -> Result<(), turbomcp_core::McpError> {
    for ext in extensions {
        if ext.protocol_versions().contains(version) {
            ext.transform_resources(resources, params, context).await?;
        }
    }
    Ok(())
}

/// Run every speaking extension's `resources/templates/list` transform.
pub(crate) async fn transform_resource_templates(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
    templates: &mut Vec<neutral::ResourceTemplate>,
    params: &neutral::ListParams,
    context: &RequestContext,
) -> Result<(), turbomcp_core::McpError> {
    for ext in extensions {
        if ext.protocol_versions().contains(version) {
            ext.transform_resource_templates(templates, params, context)
                .await?;
        }
    }
    Ok(())
}

/// Run every speaking extension's `authorize_tool_call` hook in registration
/// order.
pub(crate) fn authorize_tool_call(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
    tool: &neutral::Tool,
    context: &RequestContext,
) -> Result<(), turbomcp_core::McpError> {
    for ext in extensions {
        if ext.protocol_versions().contains(version) {
            ext.authorize_tool_call(tool, context)?;
        }
    }
    Ok(())
}

/// Offer a `resources/read` URI to each extension that speaks `version` and
/// either does not require client declaration or was declared by this caller.
/// The first claim wins.
pub(crate) async fn read_resource(
    extensions: &[Arc<dyn Extension>],
    version: &ProtocolVersion,
    uri: &str,
    context: &RequestContext,
) -> Option<Result<neutral::ReadResourceResult, turbomcp_core::McpError>> {
    for ext in extensions {
        if ext.protocol_versions().contains(version)
            && (!ext.requires_client_declaration() || context.supports_extension(ext.id()))
            && let Some(result) = ext.read_resource(uri, context).await
        {
            return Some(result);
        }
    }
    None
}
