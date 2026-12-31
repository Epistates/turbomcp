//! The client-serving handler — how a client answers server→client requests.
//!
//! A server can call *back* to the client: ask the user to fill a form
//! (`elicitation/create`), run an LLM sampling turn (`sampling/createMessage`),
//! or list the client's roots (`roots/list`). Each is its own trait —
//! [`ElicitationHandler`], [`SamplingHandler`], [`RootsHandler`], plus
//! [`NotificationHandler`] for the fire-and-forget direction — and **the ones a
//! client registers are exactly the capabilities it advertises**. There is no
//! separate capability list to keep in step, because a server must not send
//! what the client did not declare, and a declaration that disagrees with the
//! code is invisible to both sides.
//!
//! The framework routes inbound requests to the registered set on both
//! delivery models:
//!
//! - **Legacy inline bidi** — the request arrives as a real server→client
//!   JSON-RPC request mid-handler; the [`Connection`](crate::Connection) actor
//!   dispatches it here and writes the response back.
//! - **Draft MRTR** — the request is packaged into an `InputRequiredResult`; the
//!   [`Client`](crate::Client) MRTR loop pulls each packaged request, dispatches
//!   it here, and re-issues the original call with the gathered `inputResponses`.
//!
//! Both paths funnel through [`dispatch_server_request`], so a handler answers
//! identically regardless of version.
//!
//! `#[async_trait]` is used deliberately here: the handler is a
//! cold-path, user-provided trait object — exactly the case native AFIT can't
//! store as `dyn`.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;

use async_trait::async_trait;
#[cfg(test)]
use serde_json::json;
use serde_json::{Map, Value};
use turbomcp_core::{JsonRpcError, ProtocolVersion};
use turbomcp_protocol::methods::request;
use turbomcp_protocol::neutral;

use crate::error::{ClientError, ClientResult};

/// Where an inbound server→client request arrived from (SEP-2260).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InboundStreamOrigin {
    /// Arrived on the response stream of this client's outbound request with
    /// the given id (for example, a Streamable HTTP `POST` SSE stream).
    OutboundRequest(turbomcp_core::RequestId),
    /// Arrived without transport-level association to a specific outbound
    /// request (for example, a standalone SSE `GET` stream, stdio, WebSocket,
    /// or task polling).
    Unassociated,
}

/// What a handler knows about the server request it is answering, beyond the
/// request's own params: passed to every handler method.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct HandlerContext {
    /// The server's JSON-RPC request id (`2025-*`); `None` for a
    /// `2026-07-28` input request, which travels inside the call that needs
    /// it and has an [`input_key`](Self::input_key) instead.
    pub request_id: Option<turbomcp_core::RequestId>,
    /// The `inputRequests` key a `2026-07-28` input request was sent under.
    pub input_key: Option<String>,
    /// The revision this connection negotiated.
    pub protocol_version: ProtocolVersion,
    /// The request's `_meta`, as the server sent it (trace context, the
    /// related task, …).
    pub meta: Map<String, Value>,
    /// Fires when the server cancels the request (`notifications/cancelled`)
    /// or the connection closes; the handler's future is dropped then too,
    /// so this is for work it spawned.
    pub cancellation: turbomcp_core::CancellationToken,
    /// For a URL-mode elicitation, the URL the client checked, parsed (the
    /// request's `url` is its canonical form). The spec asks a client to
    /// show which domain the user is sent to and to warn about Punycode:
    /// [`host_str`](url::Url::host_str) is that domain, and an
    /// internationalized one is in Punycode, its labels starting `xn--`.
    pub url: Option<url::Url>,
    /// Which inbound stream delivered this server→client request (SEP-2260).
    pub origin: InboundStreamOrigin,
}

impl HandlerContext {
    pub(crate) fn new(
        protocol_version: ProtocolVersion,
        params: Option<&Value>,
        cancellation: turbomcp_core::CancellationToken,
    ) -> Self {
        Self {
            request_id: None,
            input_key: None,
            protocol_version,
            meta: params
                .and_then(|p| p.get("_meta"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            cancellation,
            url: None,
            origin: InboundStreamOrigin::Unassociated,
        }
    }

    pub(crate) fn with_request_id(mut self, id: turbomcp_core::RequestId) -> Self {
        self.request_id = Some(id);
        self
    }

    pub(crate) fn with_input_key(mut self, key: impl Into<String>) -> Self {
        self.input_key = Some(key.into());
        self
    }

    pub(crate) fn with_origin(mut self, origin: InboundStreamOrigin) -> Self {
        self.origin = origin;
        self
    }
}

/// Answers `elicitation/create`: registering one declares `elicitation.form`.
#[async_trait]
pub trait ElicitationHandler: Send + Sync + 'static {
    /// Present `request.message` + `request.requested_schema` to the user and
    /// return their [`ElicitOutcome`](neutral::ElicitOutcome). Declining is
    /// always valid. `ctx` is what is known about the request.
    ///
    /// An `Err` answers the server with that JSON-RPC error rather than a
    /// user's decision: for a client that can't put the question to anyone
    /// right now (a gateway whose caller can't elicit), which is not the
    /// same as the user cancelling.
    async fn elicit(
        &self,
        ctx: &HandlerContext,
        request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome>;

    /// Whether this client can also send the user out of band to a URL
    /// (`mode: "url"`), which declares `elicitation.url`.
    ///
    /// Defaults to `false`, and the direction of that default is deliberate:
    /// under-declaring costs a feature, over-declaring strands the user on a
    /// consent page the client never opens. Answering `true` means
    /// [`elicit_url`](Self::elicit_url) actually navigates somewhere.
    fn supports_url_mode(&self) -> bool {
        false
    }

    /// Present a URL-mode elicitation. Only called when
    /// [`supports_url_mode`](Self::supports_url_mode) is `true`; the default
    /// declines, which is the honest answer for a client that cannot navigate.
    ///
    /// `request.url` has been checked (an `http` or `https` URL with a host
    /// and no credentials) and is in canonical form, and
    /// [`ctx.url`](HandlerContext::url) is the same URL parsed: show the user
    /// its domain, and warn when that is Punycode (`xn--`).
    ///
    /// When to return depends on the revision
    /// ([`ctx.protocol_version`](HandlerContext::protocol_version)). On
    /// `2026-07-28`, return once the user says they are done, not when the
    /// browser opens: an `Accept` retries the call at once, and a server
    /// whose interaction hasn't finished asks again, up to the client's
    /// round limit. On `2025-11-25`, `Accept` says the user agreed to go,
    /// and the server reports the end through
    /// [`on_elicitation_complete`](Self::on_elicitation_complete).
    async fn elicit_url(
        &self,
        ctx: &HandlerContext,
        request: neutral::ElicitUrlParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        let _ = (ctx, request);
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Decline,
            Map::new(),
        ))
    }

    /// An out-of-band interaction started by a URL-mode `elicitation/create`
    /// finished (`notifications/elicitation/complete`): retry the request that
    /// needed it, dismiss the "waiting on you" UI, or ignore it.
    ///
    /// Per spec you **must ignore** ids you don't recognize or have already
    /// completed, and must not *rely* on this arriving — it is a server MAY,
    /// so keep the manual retry/cancel controls working regardless. The
    /// default ignores it.
    async fn on_elicitation_complete(&self, elicitation_id: String) {
        let _ = elicitation_id;
    }
}

/// Answers `sampling/createMessage`: registering one declares `sampling`.
#[async_trait]
pub trait SamplingHandler: Send + Sync + 'static {
    /// Run an LLM turn over `params.messages` and return the model's reply.
    /// `ctx` is what is known about the request.
    ///
    /// Returning [`ClientError::Rpc`] lets the handler pick the JSON-RPC code
    /// the server sees; anything else becomes `-32603`.
    async fn create_message(
        &self,
        ctx: &HandlerContext,
        params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult>;

    /// Which sampling features this client honours, declared as
    /// `sampling.context` / `sampling.tools`.
    ///
    /// Both default to `false`. A server that sees no `tools` will not send
    /// `tools`/`toolChoice`, and one that sees no `context` will send only
    /// `includeContext: "none"` — so the default costs features rather than
    /// correctness, which is the right way round.
    fn capability(&self) -> neutral::SamplingCapability {
        neutral::SamplingCapability::default()
    }
}

/// Answers `roots/list`: registering one declares `roots`.
#[async_trait]
pub trait RootsHandler: Send + Sync + 'static {
    /// The roots this client exposes to the server.
    ///
    /// A [`Root`](neutral::Root) can only be built from a `file://` URI, which
    /// is the one shape rule the roots spec states — a root is a permission
    /// statement, and a server acting on `https://…` would be acting on a
    /// boundary this client never drew. A `Vec<Root>` converts with `.into()`.
    /// `ctx` is what is known about the request.
    async fn list_roots(&self, ctx: &HandlerContext) -> ClientResult<neutral::ListRootsResult>;

    /// Whether this client emits `notifications/roots/list_changed` when its
    /// roots change, declared as `roots.listChanged`.
    ///
    /// Answer `true` only if something actually calls
    /// [`Client::notify_roots_changed`](crate::Client::notify_roots_changed);
    /// a server that believes the notification is coming will stop re-polling.
    fn list_changed(&self) -> bool {
        false
    }
}

/// Observes server→client *notifications*. Declares no capability: receiving
/// notifications is not something a client opts into.
///
/// Implement the typed hooks for the notifications you care about, or
/// [`on_notification`](Self::on_notification) to see every one as sent; a
/// notification reaches its typed hook (when it parses) and then
/// `on_notification`. All default to doing nothing.
#[async_trait]
pub trait NotificationHandler: Send + Sync + 'static {
    /// Observe every notification: `notifications/progress`,
    /// `notifications/message`, `*_list_changed`, `resources/updated`, and
    /// the rest, as sent. Fire-and-forget.
    ///
    /// The response cache is invalidated by `list_changed` notifications
    /// independently of this hook, and
    /// `notifications/elicitation/complete` also routes to
    /// [`ElicitationHandler::on_elicitation_complete`]. Progress for a call
    /// made with [`CallOptions::on_progress`](crate::CallOptions::on_progress)
    /// goes to that call instead of here.
    async fn on_notification(&self, method: String, params: Option<Value>) {
        let _ = (method, params);
    }

    /// A `notifications/message` log entry (sent once the client chose a
    /// level with `ClientBuilder::with_log_level` or `Client::set_level`).
    async fn on_log_message(&self, message: neutral::LogMessage) {
        let _ = message;
    }

    /// A `notifications/progress` update for `token` that no call claimed.
    async fn on_progress(&self, token: Value, progress: neutral::Progress) {
        let _ = (token, progress);
    }

    /// `notifications/resources/updated`: the resource at `uri` changed.
    async fn on_resource_updated(&self, uri: String) {
        let _ = uri;
    }

    /// `notifications/tools/list_changed`.
    async fn on_tools_list_changed(&self) {}

    /// `notifications/prompts/list_changed`.
    async fn on_prompts_list_changed(&self) {}

    /// `notifications/resources/list_changed`.
    async fn on_resources_list_changed(&self) {}
}

/// Hand `method` to `handler`'s typed hook, when it has one and the params
/// parse, then to its catch-all.
pub(crate) async fn deliver_notification(
    handler: &dyn NotificationHandler,
    method: String,
    params: Option<Value>,
) {
    use turbomcp_protocol::methods::notification;
    let p = params.as_ref();
    match method.as_str() {
        notification::MESSAGE => {
            if let Some(message) = p.and_then(neutral::LogMessage::from_params) {
                handler.on_log_message(message).await;
            }
        }
        notification::PROGRESS => {
            if let (Some(token), Some(progress)) = (
                p.and_then(|p| p.get("progressToken")).cloned(),
                p.and_then(neutral::Progress::from_params),
            ) {
                handler.on_progress(token, progress).await;
            }
        }
        notification::RESOURCES_UPDATED => {
            if let Some(uri) = p.and_then(|p| p.get("uri")).and_then(Value::as_str) {
                handler.on_resource_updated(uri.to_owned()).await;
            }
        }
        notification::TOOLS_LIST_CHANGED => handler.on_tools_list_changed().await,
        notification::PROMPTS_LIST_CHANGED => handler.on_prompts_list_changed().await,
        notification::RESOURCES_LIST_CHANGED => handler.on_resources_list_changed().await,
        _ => {}
    }
    handler.on_notification(method, params).await;
}

/// How many URL-mode elicitation ids a client remembers awaiting completion.
const MAX_OUTSTANDING_ELICITATIONS: usize = 1024;

/// The handlers a client registered, and the capability declaration derived
/// from them.
///
/// Registration *is* the declaration. A client cannot advertise elicitation it
/// cannot answer, nor answer sampling it never advertised, because there is one
/// source for both: this set. The server refuses to send what the client did
/// not declare (SEP-2322), so the two failure modes a hand-written capability
/// object produces — a handler the server never calls, and a call the handler
/// refuses — stop being expressible.
///
/// Crate-internal: callers register handlers through
/// [`ClientBuilder`](crate::ClientBuilder), never by assembling this set.
#[derive(Clone, Default)]
pub(crate) struct ClientHandlers {
    pub(crate) elicitation: Option<Arc<dyn ElicitationHandler>>,
    pub(crate) sampling: Option<Arc<dyn SamplingHandler>>,
    pub(crate) roots: Option<Arc<dyn RootsHandler>>,
    pub(crate) notifications: Option<Arc<dyn NotificationHandler>>,
    /// Client extensions: the `resultType`s and notifications they claim.
    pub(crate) extensions: Vec<Arc<dyn crate::ClientExtension>>,
    /// URL-mode elicitation ids this client has actually been sent and has not
    /// yet seen completed.
    ///
    /// "Clients MUST ignore completion notifications for unknown or
    /// already-completed elicitation IDs" — which needs a record of what was
    /// asked, and there was none: every `notifications/elicitation/complete`
    /// reached the handler, including one naming an id this client never saw.
    /// Shared across clones because the dispatcher and the notification router
    /// run on different tasks.
    /// In the order they arrived, so the oldest goes first at the bound.
    outstanding_elicitations: Arc<Mutex<VecDeque<String>>>,
}

impl core::fmt::Debug for ClientHandlers {
    /// Which features are served, never the user's trait objects.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClientHandlers")
            .field("elicitation", &self.elicitation.is_some())
            .field("sampling", &self.sampling.is_some())
            .field("roots", &self.roots.is_some())
            .field("notifications", &self.notifications.is_some())
            .field(
                "extensions",
                &self.extensions.iter().map(|e| e.id()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl ClientHandlers {
    /// These handlers, falling back to `global`'s for what they don't answer.
    pub(crate) fn over(&self, global: &ClientHandlers) -> ClientHandlers {
        ClientHandlers {
            elicitation: self
                .elicitation
                .clone()
                .or_else(|| global.elicitation.clone()),
            sampling: self.sampling.clone().or_else(|| global.sampling.clone()),
            roots: self.roots.clone().or_else(|| global.roots.clone()),
            ..global.clone()
        }
    }

    /// Whether these handlers answer the server→client request `method`.
    pub(crate) fn answers(&self, method: &str) -> bool {
        match method {
            request::ELICITATION_CREATE => self.elicitation.is_some(),
            request::SAMPLING_CREATE_MESSAGE => self.sampling.is_some(),
            request::ROOTS_LIST => self.roots.is_some(),
            _ => false,
        }
    }

    /// The extension claiming `result_type`, if one does.
    pub(crate) fn claiming_result(
        &self,
        result_type: &str,
    ) -> Option<&Arc<dyn crate::ClientExtension>> {
        self.extensions
            .iter()
            .find(|e| e.result_types().contains(&result_type))
    }

    /// The extension claiming notification `method`, if one does.
    pub(crate) fn claiming_notification(
        &self,
        method: &str,
    ) -> Option<&Arc<dyn crate::ClientExtension>> {
        self.extensions
            .iter()
            .find(|e| e.notifications().contains(&method))
    }

    /// Note the `elicitationId` of an inbound URL-mode `elicitation/create`,
    /// so the paired `notifications/elicitation/complete` is recognized.
    ///
    /// Called from the *routing* step rather than the spawned dispatch task:
    /// the completion may follow the request immediately, and registering on
    /// the task would lose the race for exactly the server that is quickest to
    /// tell us the user is done.
    pub(crate) fn expect_elicitation(
        &self,
        version: &ProtocolVersion,
        method: &str,
        params: Option<&Value>,
    ) {
        // Only an id a completion could ever arrive for: `elicitation/complete`
        // exists on 2025-11-25 alone, and a URL-mode request this client will
        // refuse (it declared no URL mode) completes nothing. Recording those
        // grew the set without bound, at the server's pace.
        if method != request::ELICITATION_CREATE
            || *version != ProtocolVersion::V2025_11_25
            || !self
                .elicitation
                .as_ref()
                .is_some_and(|h| h.supports_url_mode())
        {
            return;
        }
        let Some(params) = params else { return };
        if params.get("mode").and_then(Value::as_str) != Some("url") {
            return;
        }
        if let Some(id) = params
            .get("elicitationId")
            .and_then(Value::as_str)
            // Refused when the request is parsed, so never worth keeping.
            .filter(|id| id.len() <= turbomcp_core::budget::MAX_NAME_BYTES)
        {
            let mut outstanding = self.outstanding_elicitations.lock();
            if outstanding.iter().any(|known| known == id) {
                return;
            }
            // A completion is a MAY, so some ids are never claimed; a bound
            // keeps a long-lived client from holding them all, and the one
            // that goes is the oldest (it used to be the smallest by string
            // order, which could be the newest).
            if outstanding.len() >= MAX_OUTSTANDING_ELICITATIONS {
                outstanding.pop_front();
            }
            outstanding.push_back(id.to_owned());
        }
    }

    /// Take `id` if it names an elicitation this client is still waiting on.
    ///
    /// `false` covers both halves of the spec's MUST: an id the server never
    /// sent us, and one a previous notification already completed.
    pub(crate) fn claim_elicitation(&self, id: &str) -> bool {
        let mut outstanding = self.outstanding_elicitations.lock();
        match outstanding.iter().position(|known| known == id) {
            Some(at) => outstanding.remove(at).is_some(),
            None => false,
        }
    }

    /// The capability declaration these handlers imply.
    #[must_use]
    pub fn capabilities(&self) -> neutral::ClientCapabilities {
        let mut caps = neutral::ClientCapabilities::new();
        caps.elicitation = self
            .elicitation
            .as_ref()
            .map(|h| neutral::ElicitationCapability::form().with_url(h.supports_url_mode()));
        caps.sampling = self.sampling.as_ref().map(|h| h.capability());
        caps.roots = self
            .roots
            .as_ref()
            .map(|h| neutral::RootsCapability::new().with_list_changed(h.list_changed()));
        caps
    }
}

/// Dispatch one server→client request (`method` + `params`) to `handlers` and
/// return the JSON result value, or a JSON-RPC error to send back.
///
/// Shared by the inline-bidi path (actor) and the MRTR loop (client), so the two
/// delivery models answer identically. A method whose handler is unregistered
/// answers `-32601`: the client never declared it, so the server should not
/// have asked, and claiming otherwise would hide the mismatch.
///
/// `version` is the session's negotiated revision, which decides how a result
/// is rendered — `2025-06-18` has no multi-block sampling content.
pub(crate) async fn dispatch_server_request(
    handlers: &ClientHandlers,
    ctx: &HandlerContext,
    method: &str,
    params: Option<Value>,
) -> Result<Value, JsonRpcError> {
    use futures::FutureExt as _;
    match std::panic::AssertUnwindSafe(dispatch_server_request_inner(handlers, ctx, method, params))
        .catch_unwind()
        .await
    {
        Ok(result) => result,
        Err(_) => {
            tracing::error!(
                method,
                "client handler panicked while answering server request"
            );
            Err(internal_error("client handler panicked"))
        }
    }
}

async fn dispatch_server_request_inner(
    handlers: &ClientHandlers,
    ctx: &HandlerContext,
    method: &str,
    params: Option<Value>,
) -> Result<Value, JsonRpcError> {
    let version = &ctx.protocol_version;
    match method {
        // A revision before `2025-06-18` has no elicitation, so this client
        // declared none there.
        request::ELICITATION_CREATE if !version.supports_elicitation() => {
            Err(not_supported(method))
        }
        request::ELICITATION_CREATE => {
            // The wire discriminates on `mode`; absent means form (the shape
            // that predates URL mode). Anything else — a mode from a future
            // revision, or a typo like "URL" — is a mode this client did not
            // declare, which is the same answer as one it cannot present.
            //
            // "Server sends an `elicitation/create` request with a mode not
            // declared in client capabilities: -32602" is a client MUST on
            // revisions that define elicitation, including when no elicitation
            // capability was declared at all. Declining instead tells the
            // server the *user* refused, which is a different and untrue fact.
            match params
                .as_ref()
                .and_then(|p| p.get("mode"))
                .map(|m| m.as_str())
            {
                None | Some(Some("form")) => {
                    let Some(handler) = handlers.elicitation.as_ref() else {
                        return Err(undeclared_elicitation_error(params.as_ref()));
                    };
                    let request = parse_elicit_params(params, version)?;
                    let schema = request.requested_schema.clone();
                    let outcome = handler.elicit(ctx, request).await.map_err(handler_error)?;
                    check_form_answer(&schema, &outcome)?;
                    Ok(outcome.to_wire(version))
                }
                Some(Some("url")) => {
                    let Some(handler) = handlers
                        .elicitation
                        .as_ref()
                        .filter(|h| h.supports_url_mode())
                    else {
                        return Err(undeclared_elicitation_error(params.as_ref()));
                    };
                    let (request, url) = parse_elicit_url_params(params, version)?;
                    let ctx = HandlerContext {
                        url: Some(url),
                        ..ctx.clone()
                    };
                    let outcome = handler
                        .elicit_url(&ctx, request)
                        .await
                        .map_err(handler_error)?;
                    // A URL-mode answer carries no content: the form, if any,
                    // was filled in out of band.
                    let mut wire = outcome.to_wire(version);
                    if let Some(obj) = wire.as_object_mut() {
                        obj.remove("content");
                    }
                    Ok(wire)
                }
                Some(_) => Err(undeclared_elicitation_error(params.as_ref())),
            }
        }
        request::SAMPLING_CREATE_MESSAGE => {
            let handler = handlers
                .sampling
                .as_ref()
                .ok_or_else(|| not_supported(method))?;
            let raw = params.unwrap_or(Value::Null);
            // "if this field is provided": present and non-null, however it
            // parses. Parsing drops a malformed tool or `toolChoice`, which
            // used to make `"tools": [{}]` count as no tools, while an
            // explicit JSON `null` means absent (`Option::None`).
            let provides_tools = raw.get("tools").is_some_and(|v| !v.is_null())
                || raw.get("toolChoice").is_some_and(|v| !v.is_null());
            let mut params = neutral::CreateMessageParams::from_wire(&raw)
                .map_err(|e| invalid_params(&e.to_string()))?;
            // "The client MUST return an error if this field is provided but
            // ClientCapabilities.sampling.tools is not declared" — the server
            // is supposed to have checked, so this is the backstop for one
            // that did not.
            let declared = handler.capability();
            if !declared.tools && (provides_tools || params.uses_tools()) {
                return Err(invalid_params("this client did not declare sampling.tools"));
            }
            // Context is a request every revision lets a client ignore ("The
            // client MAY ignore this request"), and `2025-06-18` has no
            // `sampling.context` to declare: undeclared, it is ignored.
            if !declared.context && params.uses_context() {
                tracing::debug!("sampling asked for context this client didn't declare; ignored");
                params.include_context = None;
            }
            // The conversation the server sent has to obey the tool-use MUSTs
            // too; answering an unbalanced one would hand the model a prompt
            // with a hole in it and blame the reply on this client.
            params
                .validate()
                .map_err(|e| invalid_params(&e.to_string()))?;
            let result = handler
                .create_message(ctx, params)
                .await
                .map_err(handler_error)?;
            result
                .to_wire(version)
                .map_err(|e| internal_error(&e.to_string()))
        }
        request::ROOTS_LIST => handlers
            .roots
            .as_ref()
            .ok_or_else(|| not_supported(method))?
            .list_roots(ctx)
            .await
            .map(|roots| roots.to_wire(version))
            .map_err(handler_error),
        other => Err(JsonRpcError {
            code: turbomcp_core::codes::METHOD_NOT_FOUND,
            message: format!("method not found: {other}"),
            data: None,
        }),
    }
}

/// Turn a handler's error into the JSON-RPC error to send back.
///
/// A handler that returned [`ClientError::Rpc`] chose a code deliberately;
/// flattening everything to `-32603` discarded it, so a handler could never
/// answer `-32602` for params it judged invalid. Anything else is genuinely
/// an internal failure of this client.
fn handler_error(err: ClientError) -> JsonRpcError {
    match err {
        ClientError::Rpc(rpc) => rpc,
        other => internal_error(&other.to_string()),
    }
}

/// A method the client never declared a handler for.
fn not_supported(method: &str) -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::METHOD_NOT_FOUND,
        message: format!("this client does not support {method}"),
        data: None,
    }
}

/// Parse a URL-mode `elicitation/create` request's params, refusing what the
/// spec requires and a handler shouldn't have to check: "The `url` parameter
/// MUST contain a valid URL", here an `http` or `https` one (a `file:`,
/// `javascript:` or `data:` URL is not somewhere to send a user), and the
/// fields `version`'s schema requires. `2025-11-25` requires `elicitationId`,
/// which its `notifications/elicitation/complete` refers back to; the
/// `2026-07-28` schema has neither, and `2025-06-18` has no URL mode at all.
///
/// The URL handed on is the one checked, in its canonical (WHATWG) form,
/// with the parsed URL beside it. The raw string can read differently from
/// what was checked: `https://evil.example\@good.example/` has the host
/// `evil.example` (`\` is a path separator), and a person reads
/// `@good.example`.
fn parse_elicit_url_params(
    params: Option<Value>,
    version: &ProtocolVersion,
) -> Result<(neutral::ElicitUrlParams, url::Url), JsonRpcError> {
    if matches!(version, ProtocolVersion::V2025_06_18) {
        return Err(invalid_params(
            "2025-06-18 has no url-mode elicitation; its only mode is the form",
        ));
    }
    let params = params.ok_or_else(|| invalid_params("elicitation/create requires params"))?;
    let field = |name: &str| {
        params.get(name).and_then(Value::as_str).ok_or_else(|| {
            invalid_params(&format!("url-mode elicitation/create requires `{name}`"))
        })
    };
    let message = field("message")?.to_owned();
    let id = if matches!(version, ProtocolVersion::V2025_11_25) {
        Some(field("elicitationId")?.to_owned())
    } else {
        params
            .get("elicitationId")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    // The client keeps the id until its completion arrives, and a gateway
    // keeps it per upstream for an hour.
    if id
        .as_ref()
        .is_some_and(|id| id.len() > turbomcp_core::budget::MAX_NAME_BYTES)
    {
        return Err(invalid_params(&format!(
            "an elicitationId can be at most {} bytes",
            turbomcp_core::budget::MAX_NAME_BYTES
        )));
    }
    let url = field("url")?;
    if url.len() > 2048 {
        return Err(invalid_params(
            "url-mode elicitation `url` exceeds 2048 bytes",
        ));
    }
    if url.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
    }) {
        return Err(invalid_params(
            "url-mode elicitation `url` must not contain control or BiDi override characters",
        ));
    }
    let parsed = url::Url::parse(url)
        .map_err(|e| invalid_params(&format!("url-mode elicitation `url` is not a URL: {e}")))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(invalid_params(&format!(
            "url-mode elicitation `url` must be http or https, not `{}:`",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(invalid_params(
            "url-mode elicitation `url` must include a host",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid_params(
            "url-mode elicitation `url` must not contain embedded userinfo credentials",
        ));
    }
    let request = neutral::ElicitUrlParams::new(message, parsed.as_str());
    let request = match id {
        Some(id) => request.with_elicitation_id(id),
        None => request,
    };
    Ok((request, parsed))
}

/// `INVALID_PARAMS` error for an `elicitation/create` request whose mode was
/// not declared in `ClientCapabilities.elicitation` (including when no
/// `ElicitationHandler` is registered at all).
pub(crate) fn undeclared_elicitation_error(params: Option<&Value>) -> JsonRpcError {
    match params
        .as_ref()
        .and_then(|p| p.get("mode"))
        .map(|m| m.as_str())
    {
        None | Some(Some("form")) => invalid_params(
            "this client did not declare elicitation mode `form` (no handler registered)",
        ),
        Some(Some("url")) => {
            invalid_params("this client did not declare elicitation.url (no handler registered)")
        }
        Some(other) => invalid_params(&format!(
            "this client did not declare elicitation mode {} (no handler registered)",
            other.unwrap_or("<non-string>")
        )),
    }
}

/// Compile a schema a server sent: its regular expressions are held to the
/// budget's size and backtracking limits, far below the engine's own
/// defaults, and external `$ref` resolution is disabled unconditionally via
/// `.offline()`. The caller has checked the schema against the budget.
#[cfg(feature = "schema-validation")]
pub(crate) fn compile_peer_schema(
    schema: &Value,
) -> Result<jsonschema::Validator, jsonschema::ValidationError<'static>> {
    use turbomcp_core::budget::{MAX_PATTERN_BACKTRACK, MAX_PATTERN_BYTES, MAX_PATTERN_DFA_BYTES};
    jsonschema::options()
        .offline()
        .with_pattern_options(
            jsonschema::PatternOptions::fancy_regex()
                .size_limit(MAX_PATTERN_BYTES)
                .dfa_size_limit(MAX_PATTERN_DFA_BYTES)
                .backtrack_limit(MAX_PATTERN_BACKTRACK),
        )
        .build(schema)
}

/// Hold a form answer to the schema it was asked for ("Clients SHOULD
/// validate all responses against the provided schema"): a handler that
/// returns something else would hand the server data it never agreed to
/// take. The schema passed [`parse_elicit_params`], so compiling it is
/// within the budget; one that still doesn't compile can't be checked and
/// isn't.
fn check_form_answer(schema: &Value, outcome: &neutral::ElicitOutcome) -> Result<(), JsonRpcError> {
    #[cfg(not(feature = "schema-validation"))]
    {
        let _ = (schema, outcome);
        Ok(())
    }
    #[cfg(feature = "schema-validation")]
    {
        if outcome.action != neutral::ElicitAction::Accept {
            return Ok(());
        }
        let Ok(validator) = compile_peer_schema(schema) else {
            return Ok(());
        };
        validator
            .validate(&Value::Object(outcome.content.clone()))
            .map_err(|e| {
                internal_error(&format!(
                    "the elicitation answer does not match requestedSchema: {e}"
                ))
            })
    }
}

/// Parse a form-mode `elicitation/create` request's params into
/// [`neutral::ElicitParams`], refusing (`-32602`) what the spec doesn't
/// allow: `message` and `requestedSchema` are required, and the schema must
/// be the flat form subset `version` defines, within the schema budget. It
/// comes from the server, or a gateway's upstream, and the answer is checked
/// against it, which compiles it.
fn parse_elicit_params(
    params: Option<Value>,
    version: &ProtocolVersion,
) -> Result<neutral::ElicitParams, JsonRpcError> {
    let params = params.ok_or_else(|| invalid_params("elicitation/create requires params"))?;
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params("form elicitation/create requires `message`"))?
        .to_owned();
    let requested_schema = params
        .get("requestedSchema")
        .cloned()
        .ok_or_else(|| invalid_params("form elicitation/create requires `requestedSchema`"))?;
    let request = neutral::ElicitParams::new(message, requested_schema);
    request
        .validate_for(version)
        .map_err(|e| invalid_params(&e.to_string()))?;
    Ok(request)
}

fn invalid_params(msg: &str) -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::INVALID_PARAMS,
        message: msg.to_owned(),
        data: None,
    }
}

fn internal_error(msg: &str) -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::INTERNAL_ERROR,
        message: msg.to_owned(),
        data: None,
    }
}

#[cfg(test)]
mod test_support {
    use super::{ClientHandlers, JsonRpcError, ProtocolVersion, Value, dispatch_server_request};

    /// Dispatch on `2025-11-25`, the widest of the stateful wires — the tests
    /// that care about the revision name it themselves.
    pub(super) async fn dispatch(
        handlers: &ClientHandlers,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, JsonRpcError> {
        dispatch_on(ProtocolVersion::V2025_11_25, handlers, method, params).await
    }

    /// Dispatch on `version`.
    pub(super) async fn dispatch_on(
        version: ProtocolVersion,
        handlers: &ClientHandlers,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, JsonRpcError> {
        let ctx = super::HandlerContext::new(
            version,
            params.as_ref(),
            turbomcp_core::CancellationToken::new(),
        );
        dispatch_server_request(handlers, &ctx, method, params).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbomcp_protocol::neutral::{ElicitationCapability, RootsCapability, SamplingCapability};

    use crate::handler::test_support::dispatch;

    struct FormOnly;
    #[async_trait]
    impl ElicitationHandler for FormOnly {
        async fn elicit(
            &self,
            _ctx: &HandlerContext,
            _r: neutral::ElicitParams,
        ) -> ClientResult<neutral::ElicitOutcome> {
            Ok(neutral::ElicitOutcome::new(
                neutral::ElicitAction::Decline,
                Map::new(),
            ))
        }
    }

    struct Agentic;
    #[async_trait]
    impl ElicitationHandler for Agentic {
        async fn elicit(
            &self,
            _ctx: &HandlerContext,
            _r: neutral::ElicitParams,
        ) -> ClientResult<neutral::ElicitOutcome> {
            Ok(neutral::ElicitOutcome::new(
                neutral::ElicitAction::Decline,
                Map::new(),
            ))
        }
        fn supports_url_mode(&self) -> bool {
            true
        }
    }
    #[async_trait]
    impl SamplingHandler for Agentic {
        async fn create_message(
            &self,
            _ctx: &HandlerContext,
            _p: neutral::CreateMessageParams,
        ) -> ClientResult<neutral::CreateMessageResult> {
            Ok(neutral::CreateMessageResult::text("test-model", "ok"))
        }
        fn capability(&self) -> SamplingCapability {
            SamplingCapability::new().with_tools(true)
        }
    }
    #[async_trait]
    impl RootsHandler for Agentic {
        async fn list_roots(
            &self,
            _ctx: &HandlerContext,
        ) -> ClientResult<neutral::ListRootsResult> {
            Ok(neutral::ListRootsResult::default())
        }
        fn list_changed(&self) -> bool {
            true
        }
    }

    /// The whole point of the split: what a client answers and what it
    /// advertises come from one place, so they cannot disagree.
    #[test]
    fn registration_is_the_declaration() {
        let mut handlers = ClientHandlers::default();
        assert_eq!(handlers.capabilities(), neutral::ClientCapabilities::new());

        handlers.elicitation = Some(Arc::new(FormOnly));
        let caps = handlers.capabilities();
        assert_eq!(caps.elicitation, Some(ElicitationCapability::form()));
        assert_eq!(caps.sampling, None, "unregistered stays undeclared");
        assert_eq!(caps.roots, None);
    }

    /// Sub-capabilities travel with their handler too, so a client that opts
    /// into URL mode, agentic sampling and roots notifications says so.
    #[test]
    fn sub_capabilities_come_from_the_handler() {
        let handlers = ClientHandlers {
            elicitation: Some(Arc::new(Agentic)),
            sampling: Some(Arc::new(Agentic)),
            roots: Some(Arc::new(Agentic)),
            ..ClientHandlers::default()
        };
        let caps = handlers.capabilities();
        assert_eq!(
            caps.elicitation,
            Some(ElicitationCapability::form().with_url(true))
        );
        assert_eq!(
            caps.sampling,
            Some(SamplingCapability::new().with_tools(true))
        );
        assert_eq!(
            caps.roots,
            Some(RootsCapability::new().with_list_changed(true))
        );
    }

    /// A request whose handler is unregistered is `-32601`, not a silent
    /// success: the client never declared it, so answering anything else would
    /// hide the fact that the server should not have asked.
    #[tokio::test]
    async fn an_unregistered_method_is_method_not_found() {
        let handlers = ClientHandlers {
            elicitation: Some(Arc::new(FormOnly)),
            ..ClientHandlers::default()
        };
        let err = dispatch(&handlers, request::SAMPLING_CREATE_MESSAGE, None)
            .await
            .expect_err("sampling was never registered");
        assert_eq!(err.code, -32601);
        let err = dispatch(&handlers, request::ROOTS_LIST, None)
            .await
            .expect_err("roots was never registered");
        assert_eq!(err.code, -32601);
    }
}

#[cfg(test)]
mod must_tests {
    use super::*;
    use turbomcp_protocol::neutral::SamplingCapability;

    use crate::handler::test_support::dispatch;

    struct FormClient;
    #[async_trait]
    impl ElicitationHandler for FormClient {
        async fn elicit(
            &self,
            _ctx: &HandlerContext,
            _r: neutral::ElicitParams,
        ) -> ClientResult<neutral::ElicitOutcome> {
            Ok(neutral::ElicitOutcome::new(
                neutral::ElicitAction::Accept,
                Map::new(),
            ))
        }
    }

    struct PlainSampler;
    #[async_trait]
    impl SamplingHandler for PlainSampler {
        async fn create_message(
            &self,
            _ctx: &HandlerContext,
            _p: neutral::CreateMessageParams,
        ) -> ClientResult<neutral::CreateMessageResult> {
            Ok(neutral::CreateMessageResult::text("m", "hello"))
        }
    }

    struct PickySampler;
    #[async_trait]
    impl SamplingHandler for PickySampler {
        async fn create_message(
            &self,
            _ctx: &HandlerContext,
            _p: neutral::CreateMessageParams,
        ) -> ClientResult<neutral::CreateMessageResult> {
            Err(ClientError::Rpc(JsonRpcError {
                code: turbomcp_core::codes::INVALID_PARAMS,
                message: "messages must be non-empty".into(),
                data: None,
            }))
        }
        fn capability(&self) -> SamplingCapability {
            SamplingCapability::new().with_tools(true)
        }
    }

    fn form_only() -> ClientHandlers {
        ClientHandlers {
            elicitation: Some(Arc::new(FormClient)),
            ..ClientHandlers::default()
        }
    }

    /// A mode the client did not declare is `-32602`, not a decline.
    ///
    /// Declining says the *user* refused. The user was never asked, because
    /// this client cannot open a consent page — reporting that as a refusal
    /// tells the server something untrue and hides the misconfiguration.
    #[tokio::test]
    async fn an_undeclared_elicitation_mode_is_invalid_params() {
        let err = dispatch(
            &form_only(),
            request::ELICITATION_CREATE,
            Some(json!({ "mode": "url", "message": "Sign in", "url": "https://e.example" })),
        )
        .await
        .expect_err("a form-only client cannot present a URL");
        assert_eq!(err.code, -32602);

        // A mode from a future revision, or a typo, is equally undeclared —
        // falling through to the form branch would answer a question that was
        // not asked.
        for mode in [json!("URL"), json!("voice"), json!(7)] {
            let err = dispatch(
                &form_only(),
                request::ELICITATION_CREATE,
                Some(json!({ "mode": mode, "message": "?" })),
            )
            .await
            .expect_err("unknown mode");
            assert_eq!(err.code, -32602, "mode {mode}");
        }

        // Form mode still works, with or without the explicit discriminator.
        let schema = json!({ "type": "object", "properties": {} });
        for params in [
            json!({ "message": "?", "requestedSchema": schema }),
            json!({ "mode": "form", "message": "?", "requestedSchema": schema }),
        ] {
            assert!(
                dispatch(&form_only(), request::ELICITATION_CREATE, Some(params))
                    .await
                    .is_ok()
            );
        }
    }

    /// Tool-enabled sampling is refused by a client that declared bare
    /// `sampling`: "The client MUST return an error if this field is provided
    /// but ClientCapabilities.sampling.tools is not declared."
    #[tokio::test]
    async fn tool_enabled_sampling_needs_the_declaration() {
        let plain = ClientHandlers {
            sampling: Some(Arc::new(PlainSampler)),
            ..ClientHandlers::default()
        };
        let tool = json!({ "name": "echo", "inputSchema": { "type": "object" } });
        for params in [
            json!({ "messages": [], "maxTokens": 8, "tools": [tool] }),
            json!({ "messages": [], "maxTokens": 8, "toolChoice": { "mode": "auto" } }),
            // Provided, however malformed: still provided.
            json!({ "messages": [], "maxTokens": 8, "tools": [] }),
            json!({ "messages": [], "maxTokens": 8, "tools": [{ "bad": 1 }] }),
            json!({ "messages": [], "maxTokens": 8, "toolChoice": {} }),
        ] {
            let err = dispatch(
                &plain,
                request::SAMPLING_CREATE_MESSAGE,
                Some(params.clone()),
            )
            .await
            .expect_err("undeclared sampling feature");
            assert_eq!(err.code, -32602, "{params}");
        }
        // What it did declare still works, and so does the safe context value.
        for params in [
            json!({ "messages": [], "maxTokens": 8 }),
            json!({ "messages": [], "maxTokens": 8, "includeContext": "none" }),
        ] {
            assert!(
                dispatch(&plain, request::SAMPLING_CREATE_MESSAGE, Some(params))
                    .await
                    .is_ok()
            );
        }
    }

    /// Context a client didn't declare is a request it ignores, as every
    /// revision lets it ("The client MAY ignore this request"): `2025-06-18`
    /// has no `sampling.context` to declare, so refusing would fail a valid
    /// request. The handler is asked with no context.
    #[tokio::test]
    async fn undeclared_context_is_ignored_not_refused() {
        struct Seen(Arc<parking_lot::Mutex<Option<Option<neutral::IncludeContext>>>>);
        #[async_trait]
        impl SamplingHandler for Seen {
            async fn create_message(
                &self,
                _ctx: &HandlerContext,
                p: neutral::CreateMessageParams,
            ) -> ClientResult<neutral::CreateMessageResult> {
                *self.0.lock() = Some(p.include_context);
                Ok(neutral::CreateMessageResult::text("m", "hello"))
            }
        }
        for context in ["thisServer", "allServers"] {
            let seen = Arc::new(parking_lot::Mutex::new(None));
            let handlers = ClientHandlers {
                sampling: Some(Arc::new(Seen(Arc::clone(&seen)))),
                ..ClientHandlers::default()
            };
            dispatch(
                &handlers,
                request::SAMPLING_CREATE_MESSAGE,
                Some(json!({ "messages": [], "maxTokens": 8, "includeContext": context })),
            )
            .await
            .unwrap_or_else(|e| panic!("{context}: {e:?}"));
            let asked = (*seen.lock()).expect("the handler ran");
            assert!(
                matches!(asked, None | Some(neutral::IncludeContext::None)),
                "{context}: {asked:?}"
            );
        }
    }

    /// Params the revision cannot have produced are `-32602`, not a turn the
    /// model answers. `maxTokens` is required by every revision's schema, and
    /// an unbalanced tool conversation is a MUST on both sides.
    #[tokio::test]
    async fn malformed_sampling_params_are_refused_before_the_handler_runs() {
        let plain = ClientHandlers {
            sampling: Some(Arc::new(PlainSampler)),
            ..ClientHandlers::default()
        };
        let unanswered = json!({
            "maxTokens": 8,
            "messages": [{
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": "c1", "name": "echo", "input": {} }],
            }],
        });
        for params in [
            json!({ "messages": [] }),
            json!({ "maxTokens": 8 }),
            unanswered,
        ] {
            let err = dispatch(
                &plain,
                request::SAMPLING_CREATE_MESSAGE,
                Some(params.clone()),
            )
            .await
            .expect_err("malformed sampling params");
            assert_eq!(err.code, -32602, "{params}");
        }
    }

    /// "Clients MUST ignore completion notifications for unknown or
    /// already-completed elicitation IDs."
    ///
    /// The client kept no record of which ids it had been sent, so every
    /// notification reached the handler — including one naming an id the
    /// server invented, which is how a handler gets talked into retrying a
    /// request nobody asked about.
    #[tokio::test]
    async fn only_elicitation_ids_this_client_was_sent_are_recognized() {
        struct UrlClient;
        #[async_trait]
        impl ElicitationHandler for UrlClient {
            async fn elicit(
                &self,
                _ctx: &HandlerContext,
                _r: neutral::ElicitParams,
            ) -> ClientResult<neutral::ElicitOutcome> {
                Ok(neutral::ElicitOutcome::new(
                    neutral::ElicitAction::Decline,
                    Map::new(),
                ))
            }
            fn supports_url_mode(&self) -> bool {
                true
            }
        }

        let handlers = ClientHandlers {
            elicitation: Some(Arc::new(UrlClient)),
            ..ClientHandlers::default()
        };
        assert!(
            !handlers.claim_elicitation("never-sent"),
            "an id the server invented is unknown"
        );

        let params = json!({
            "mode": "url",
            "message": "Sign in",
            "url": "https://e.example",
            "elicitationId": "eid-1",
        });
        handlers.expect_elicitation(
            &ProtocolVersion::V2025_11_25,
            request::ELICITATION_CREATE,
            Some(&params),
        );
        dispatch(&handlers, request::ELICITATION_CREATE, Some(params.clone()))
            .await
            .expect("a url-mode client answers this");

        assert!(handlers.claim_elicitation("eid-1"), "this one was asked");
        assert!(
            !handlers.claim_elicitation("eid-1"),
            "and only once: the second notification is already-completed"
        );

        // No completion can come on 2026-07-28, which has no
        // `elicitation/complete`, so nothing is remembered there.
        handlers.expect_elicitation(
            &ProtocolVersion::V2026_07_28,
            request::ELICITATION_CREATE,
            Some(&params),
        );
        assert!(!handlers.claim_elicitation("eid-1"));
    }

    /// The handler gets the URL that was validated, in its canonical form,
    /// and the parsed URL to show the domain from. It used to get the raw
    /// string: `https://evil.example\@good.example/` passes the userinfo
    /// check (WHATWG reads `\` as `/`, so the host is `evil.example`), but a
    /// person reads `@good.example` as where they are going.
    #[tokio::test]
    async fn a_url_elicitation_hands_over_the_url_that_was_checked() {
        #[derive(Default)]
        struct UrlSpy {
            seen: Mutex<Option<(String, Option<String>)>>,
        }
        #[async_trait]
        impl ElicitationHandler for UrlSpy {
            async fn elicit(
                &self,
                _ctx: &HandlerContext,
                _r: neutral::ElicitParams,
            ) -> ClientResult<neutral::ElicitOutcome> {
                unreachable!("url mode only")
            }
            fn supports_url_mode(&self) -> bool {
                true
            }
            async fn elicit_url(
                &self,
                ctx: &HandlerContext,
                request: neutral::ElicitUrlParams,
            ) -> ClientResult<neutral::ElicitOutcome> {
                let host = ctx
                    .url
                    .as_ref()
                    .and_then(|u| u.host_str().map(str::to_owned));
                *self.seen.lock() = Some((request.url, host));
                Ok(neutral::ElicitOutcome::new(
                    neutral::ElicitAction::Decline,
                    Map::new(),
                ))
            }
        }

        let spy = Arc::new(UrlSpy::default());
        let handlers = ClientHandlers {
            elicitation: Some(Arc::clone(&spy) as Arc<dyn ElicitationHandler>),
            ..ClientHandlers::default()
        };
        let params = json!({
            "mode": "url",
            "message": "Sign in",
            "url": "https://Evil.Example\\@good.example/",
            "elicitationId": "eid-3",
        });
        dispatch(&handlers, request::ELICITATION_CREATE, Some(params))
            .await
            .expect("answered");
        let (url, host) = spy.seen.lock().take().expect("the handler ran");
        assert_eq!(url, "https://evil.example/@good.example/");
        assert_eq!(host.as_deref(), Some("evil.example"));
    }

    /// A client that declared no URL mode refuses URL-mode requests, so no
    /// completion can follow; remembering their ids grew the set at the
    /// server's pace.
    #[test]
    fn a_client_without_url_mode_remembers_no_elicitation_ids() {
        let handlers = ClientHandlers::default();
        handlers.expect_elicitation(
            &ProtocolVersion::V2025_11_25,
            request::ELICITATION_CREATE,
            Some(&json!({ "mode": "url", "elicitationId": "eid-2" })),
        );
        assert!(!handlers.claim_elicitation("eid-2"));
    }

    /// Roots that are not `file://` URIs never reach the server: the scheme is
    /// the one thing the roots spec makes a MUST, and a root is a permission
    /// statement rather than a hint.
    #[tokio::test]
    async fn only_file_uri_roots_go_on_the_wire() {
        struct Mixed;
        #[async_trait]
        impl RootsHandler for Mixed {
            async fn list_roots(
                &self,
                _ctx: &HandlerContext,
            ) -> ClientResult<neutral::ListRootsResult> {
                Ok(vec![
                    neutral::Root::new("file:///workspace").expect("a file URI"),
                    neutral::Root::new("file:///tmp/scratch")
                        .expect("a file URI")
                        .with_name("scratch"),
                ]
                .into())
            }
        }
        assert!(
            neutral::Root::new("https://example.com").is_none(),
            "a non-file root cannot even be constructed"
        );

        let handlers = ClientHandlers {
            roots: Some(Arc::new(Mixed)),
            ..ClientHandlers::default()
        };
        let out = dispatch(&handlers, request::ROOTS_LIST, None)
            .await
            .expect("roots is registered");
        assert_eq!(
            out,
            json!({ "roots": [
                { "uri": "file:///workspace" },
                { "uri": "file:///tmp/scratch", "name": "scratch" },
            ]})
        );
    }

    /// A handler that chose a JSON-RPC code keeps it. Flattening every error to
    /// `-32603` meant a client could never answer `-32602` for params it
    /// judged invalid.
    #[tokio::test]
    async fn a_handlers_chosen_error_code_survives() {
        let picky = ClientHandlers {
            sampling: Some(Arc::new(PickySampler)),
            ..ClientHandlers::default()
        };
        let err = dispatch(
            &picky,
            request::SAMPLING_CREATE_MESSAGE,
            Some(json!({ "messages": [], "maxTokens": 8 })),
        )
        .await
        .expect_err("the handler rejected it");
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("non-empty"), "{}", err.message);
    }

    /// A url-mode request must carry an http(s) `url`, a `message` and an
    /// `elicitationId`; an accepted one is answered without `content`.
    #[tokio::test]
    async fn url_mode_requests_are_checked_and_answered_without_content() {
        struct Navigator;
        #[async_trait]
        impl ElicitationHandler for Navigator {
            async fn elicit(
                &self,
                _ctx: &HandlerContext,
                _r: neutral::ElicitParams,
            ) -> ClientResult<neutral::ElicitOutcome> {
                Ok(neutral::ElicitOutcome::new(
                    neutral::ElicitAction::Decline,
                    Map::new(),
                ))
            }
            fn supports_url_mode(&self) -> bool {
                true
            }
            async fn elicit_url(
                &self,
                _ctx: &HandlerContext,
                _r: neutral::ElicitUrlParams,
            ) -> ClientResult<neutral::ElicitOutcome> {
                Ok(neutral::ElicitOutcome::new(
                    neutral::ElicitAction::Accept,
                    Map::new(),
                ))
            }
        }
        let handlers = ClientHandlers {
            elicitation: Some(Arc::new(Navigator)),
            ..ClientHandlers::default()
        };
        let ask = |url: &str, id: Option<&str>| {
            let mut params = json!({ "mode": "url", "message": "Go", "url": url });
            if let Some(id) = id {
                params["elicitationId"] = json!(id);
            }
            params
        };
        let long_id = "e".repeat(turbomcp_core::budget::MAX_NAME_BYTES + 1);
        for (params, why) in [
            (ask("file:///etc/passwd", Some("e")), "file:"),
            (ask("javascript:alert(1)", Some("e")), "javascript:"),
            (ask("not a url", Some("e")), "unparsable"),
            (ask("https://ok.example", None), "no elicitationId"),
            (
                ask("https://ok.example", Some(&long_id)),
                "an overlong elicitationId",
            ),
        ] {
            let err = dispatch(&handlers, request::ELICITATION_CREATE, Some(params))
                .await
                .expect_err(why);
            assert_eq!(err.code, -32602, "{why}");
        }
        let answer = dispatch(
            &handlers,
            request::ELICITATION_CREATE,
            Some(ask("https://ok.example", Some("e"))),
        )
        .await
        .unwrap();
        assert_eq!(
            answer,
            json!({ "action": "accept" }),
            "url mode omits content"
        );

        // The 2026-07-28 schema has no `elicitationId`: a request without one
        // is the normal shape there. 2025-06-18 has no URL mode at all.
        let on = crate::handler::test_support::dispatch_on;
        let modern = on(
            ProtocolVersion::V2026_07_28,
            &handlers,
            request::ELICITATION_CREATE,
            Some(ask("https://ok.example", None)),
        )
        .await
        .expect("a 2026-07-28 url elicitation carries no elicitationId");
        assert_eq!(modern, json!({ "action": "accept" }));
        let old = on(
            ProtocolVersion::V2025_06_18,
            &handlers,
            request::ELICITATION_CREATE,
            Some(ask("https://ok.example", Some("e"))),
        )
        .await
        .expect_err("2025-06-18 has no url mode");
        assert_eq!(old.code, -32602);
    }

    /// A form answer that breaks the schema it was asked for is not sent.
    #[tokio::test]
    #[cfg(feature = "schema-validation")]
    async fn a_form_answer_must_match_its_schema() {
        struct Sloppy;
        #[async_trait]
        impl ElicitationHandler for Sloppy {
            async fn elicit(
                &self,
                _ctx: &HandlerContext,
                _r: neutral::ElicitParams,
            ) -> ClientResult<neutral::ElicitOutcome> {
                let mut content = Map::new();
                content.insert("age".into(), json!("old"));
                Ok(neutral::ElicitOutcome::new(
                    neutral::ElicitAction::Accept,
                    content,
                ))
            }
        }
        let handlers = ClientHandlers {
            elicitation: Some(Arc::new(Sloppy)),
            ..ClientHandlers::default()
        };
        let err = dispatch(
            &handlers,
            request::ELICITATION_CREATE,
            Some(json!({
                "message": "Age?",
                "requestedSchema": {
                    "type": "object",
                    "properties": { "age": { "type": "integer" } },
                },
            })),
        )
        .await
        .expect_err("refused");
        assert_eq!(err.code, -32603);
    }

    /// A form request the spec doesn't allow is refused before the handler
    /// runs or its schema compiles: `message` and `requestedSchema` are
    /// required, and the schema is the flat form subset, within the budget
    /// every peer schema gets.
    #[tokio::test]
    async fn a_form_request_outside_the_subset_is_refused_before_compiling() {
        let handlers = form_only();
        let wide: Map<String, Value> = (0..turbomcp_core::budget::MAX_SCHEMA_NODES)
            .map(|i| (format!("p{i}"), json!({ "type": "string" })))
            .collect();
        let nested = json!({ "address": { "type": "object", "properties": {} } });
        for (params, why) in [
            (
                json!({ "requestedSchema": { "type": "object", "properties": {} } }),
                "no message",
            ),
            (json!({ "message": "?" }), "no requestedSchema"),
            (
                json!({ "message": "?", "requestedSchema": { "type": "object", "properties": nested } }),
                "a nested object",
            ),
            (
                json!({ "message": "?", "requestedSchema": { "type": "object", "properties": wide } }),
                "over the budget",
            ),
        ] {
            let err = dispatch(&handlers, request::ELICITATION_CREATE, Some(params))
                .await
                .expect_err(why);
            assert_eq!(err.code, turbomcp_core::codes::INVALID_PARAMS, "{why}");
        }
    }

    /// Peer schemas are compiled offline so untrusted external `$ref`s (such
    /// as a relative `$ref` under an `https:` `$id`, a `file://` URI, or an
    /// `https://` URL) never perform network or filesystem I/O.
    #[test]
    #[cfg(feature = "schema-validation")]
    fn compile_peer_schema_rejects_external_refs_offline() {
        let relative_under_https_id = json!({
            "$id": "https://example.com/schemas/root.json",
            "$ref": "address.json"
        });
        assert!(
            compile_peer_schema(&relative_under_https_id).is_err(),
            "relative $ref under https: $id must fail offline"
        );

        let file_ref = json!({ "$ref": "file:///etc/passwd" });
        assert!(
            compile_peer_schema(&file_ref).is_err(),
            "file:// $ref must fail offline"
        );

        let https_ref = json!({ "$ref": "https://169.254.169.254/latest/meta-data/" });
        assert!(
            compile_peer_schema(&https_ref).is_err(),
            "https:// $ref must fail offline"
        );

        // Local fragment references continue to compile offline.
        let local_ref = json!({
            "$defs": { "count": { "type": "integer" } },
            "type": "object",
            "properties": { "n": { "$ref": "#/$defs/count" } }
        });
        assert!(compile_peer_schema(&local_ref).is_ok());
    }

    /// Even when no `ElicitationHandler` is registered at all, receiving
    /// `elicitation/create` on a revision supporting elicitation returns
    /// `INVALID_PARAMS` for the undeclared mode; pre-elicitation revisions
    /// still return `METHOD_NOT_FOUND`.
    #[tokio::test]
    async fn elicitation_without_handler_returns_invalid_params() {
        let none = ClientHandlers::default();
        for version in [
            ProtocolVersion::V2025_06_18,
            ProtocolVersion::V2025_11_25,
            ProtocolVersion::V2026_07_28,
        ] {
            for params in [
                json!({ "message": "?", "requestedSchema": { "type": "object", "properties": {} } }),
                json!({ "mode": "form", "message": "?", "requestedSchema": { "type": "object", "properties": {} } }),
                json!({ "mode": "url", "message": "Sign in", "url": "https://e.example" }),
                json!({ "mode": "voice", "message": "?" }),
            ] {
                let err = crate::handler::test_support::dispatch_on(
                    version.clone(),
                    &none,
                    request::ELICITATION_CREATE,
                    Some(params.clone()),
                )
                .await
                .expect_err("no elicitation mode declared");
                assert_eq!(
                    err.code,
                    turbomcp_core::codes::INVALID_PARAMS,
                    "{version}: {params}"
                );
            }
        }
        let err = crate::handler::test_support::dispatch_on(
            ProtocolVersion::V2025_03_26,
            &none,
            request::ELICITATION_CREATE,
            Some(json!({ "message": "?" })),
        )
        .await
        .expect_err("2025-03-26 has no elicitation");
        assert_eq!(err.code, turbomcp_core::codes::METHOD_NOT_FOUND);
    }

    /// Explicit JSON `null` for `tools` or `toolChoice` means absent, not
    /// tool-enabled sampling, so a plain sampler accepts it.
    #[tokio::test]
    async fn sampling_explicit_null_tools_and_tool_choice_are_ignored() {
        let plain = ClientHandlers {
            sampling: Some(Arc::new(PlainSampler)),
            ..ClientHandlers::default()
        };
        for params in [
            json!({ "messages": [], "maxTokens": 8, "tools": null }),
            json!({ "messages": [], "maxTokens": 8, "toolChoice": null }),
            json!({ "messages": [], "maxTokens": 8, "tools": null, "toolChoice": null }),
        ] {
            assert!(
                dispatch(
                    &plain,
                    request::SAMPLING_CREATE_MESSAGE,
                    Some(params.clone())
                )
                .await
                .is_ok(),
                "explicit null should be treated as absent: {params}"
            );
        }
    }
}
