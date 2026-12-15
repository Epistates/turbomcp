//! Draft Tasks extension augmentation (SEP-2663): offering a `tools/call` to
//! call-augmenting extensions and preparing the underlying call as a
//! [`CallRunner`] the extension can spawn.

use std::sync::Arc;

use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::oneshot;

use turbomcp_core::{
    CancellationToken, JsonRpcError, JsonRpcMessage, JsonRpcRequest, McpError, McpResult,
    ProtocolVersion, RequestContext, RequestId,
};
use turbomcp_protocol::v2026_07_28::types as v0728;
use turbomcp_protocol::{methods, neutral};

use crate::context::CallToolContext;
use crate::extension::{CallAugmentRequest, CallRunner, Extension};
use crate::mrtr::ClientHandle;
use crate::progress::ProgressReporter;
use crate::router::MethodRouter;
use crate::task_handle::{StartRequest, TaskHandle, TaskSlot};
use crate::traits::McpServerCore;

// ---- draft Tasks extension augmentation (SEP-2663) -----------------------------

/// The Tasks extension rides the stateless wire, so its errors take that
/// revision's codes.
const VERSION: ProtocolVersion = ProtocolVersion::V2026_07_28;

fn wire_error(err: &McpError) -> JsonRpcError {
    err.to_jsonrpc_error_verbose(&VERSION)
}

/// Outcome of offering a draft `tools/call` to call-augmenting extensions.
pub(super) enum AugmentOutcome {
    /// An extension took over the call (or pre-validation rejected it).
    Handled(JsonRpcMessage),
    /// No extension took over; carries the already-prepared `(params, tool)` if
    /// an extension was offered the call so the fallback path avoids re-running
    /// lookup, visibility, and schema validation.
    PassThrough(
        Option<(
            turbomcp_protocol::neutral::CallToolParams,
            Arc<turbomcp_protocol::neutral::Tool>,
        )>,
    ),
}

/// Offer a draft `tools/call` to each call-augmenting extension the client
/// declared. The first extension to take over returns [`AugmentOutcome::Handled`];
/// [`AugmentOutcome::PassThrough`] runs the call normally without repeating
/// tool lookup or validation. Only declared clients are offered augmentation —
/// SEP-2663 forbids returning a `CreateTaskResult` to a client that didn't
/// declare the extension.
pub(super) async fn try_augment_call<S: McpServerCore>(
    server: &S,
    router: &MethodRouter<S>,
    req: &JsonRpcRequest,
    ctx: &RequestContext,
    shared: &super::Shared,
    extensions: &[Arc<dyn Extension>],
    id: &RequestId,
) -> AugmentOutcome {
    let mut prepared: Option<(
        turbomcp_protocol::neutral::CallToolParams,
        Arc<turbomcp_protocol::neutral::Tool>,
    )> = None;
    for ext in extensions {
        if !(ext.augments_calls() && ctx.supports_extension(ext.id())) {
            continue;
        }
        let (params, tool) = match &prepared {
            Some((p, t)) => (p.clone(), Arc::clone(t)),
            None => {
                let p = match super::capability::prepare_tool::<S, super::capability::DraftWire>(
                    server,
                    router,
                    req,
                    ctx,
                    shared,
                    id.clone(),
                )
                .await
                {
                    Ok(p) => p,
                    Err(response) => return AugmentOutcome::Handled(*response),
                };
                let cloned = (p.0.clone(), Arc::clone(&p.1));
                prepared = Some(p);
                cloned
            }
        };
        // A deferred tool runs synchronously until its handler starts the
        // task (`call_prepared_tool` offers it again then).
        if tool.deferred_task {
            break;
        }
        let run = build_call_runner(
            server,
            router,
            params,
            ctx,
            (shared.validators.clone(), tool.output_schema.clone()),
        )
        .with_cancellation_grace(shared.handler_grace());
        if let Some(resp) = ext
            .augment_call(CallAugmentRequest {
                request: req.clone(),
                context: ctx.clone(),
                run,
                tool,
            })
            .await
        {
            return AugmentOutcome::Handled(resp);
        }
    }
    AugmentOutcome::PassThrough(prepared)
}

/// Prepare the underlying `tools/call` as a [`CallRunner`]: mint the task's
/// cancellation token, wire it into a fresh context, and build the handler
/// future that renders to draft `CallToolResult` JSON (or the JSON-RPC error).
/// The originating request returns `CreateTaskResult` immediately, so its
/// stream is gone and there is no log channel; the context reaches the task
/// instead, through one late-bound slot: `ctx.task`, `ctx.progress` (reports
/// become the task's `statusMessage`, the only progress channel a task has),
/// and the task-mediated `ClientHandle` (SEP-2663 in-execution `input_required`
/// — published via `inputRequests`, answered via `tasks/update`).
fn build_call_runner<S: McpServerCore>(
    server: &S,
    router: &MethodRouter<S>,
    params: turbomcp_protocol::neutral::CallToolParams,
    ctx: &RequestContext,
    contract: (Arc<crate::catalog::Validators>, Option<Value>),
) -> CallRunner {
    let cancel = CancellationToken::new();
    let mut call_ctx = ctx.clone();
    call_ctx.cancellation = cancel.clone();
    // The taskifying extension fills the slot via `CallRunner::attach_task`.
    // Capability gating of client input (SEP-2322 MUST) still applies — the
    // client's per-request declared capabilities travel with the handle.
    let slot = TaskSlot::default();
    let task = TaskHandle::bound(slot.clone());
    let handle =
        ClientHandle::task_mediated(ctx.client_capabilities.clone(), slot.clone(), VERSION);
    let fut = router.dispatch_call_tool(
        server.clone(),
        CallToolContext::new(call_ctx)
            .with_client(handle)
            .with_progress(ProgressReporter::for_task(task.clone()))
            .with_task(task),
        params,
    );
    let call = async move {
        let Some(f) = fut else {
            return Err(McpError::method_not_found(methods::request::TOOLS_CALL));
        };
        contract.0.output(contract.1.as_ref(), f.await?)
    };
    CallRunner::new(render(call, ctx), cancel).with_task_slot(slot)
}

/// A task's work: `call`, rendered to draft `CallToolResult` JSON or the
/// JSON-RPC error, masked as the request's would be.
fn render(
    call: impl Future<Output = McpResult<neutral::CallToolResult>> + Send + 'static,
    ctx: &RequestContext,
) -> BoxFuture<'static, Result<Value, JsonRpcError>> {
    let mask = crate::masking::enabled(&ctx.extensions);
    let masked = move |e: &McpError| crate::masking::mask_jsonrpc_error(wire_error(e), mask);
    Box::pin(async move {
        let result = call.await.map_err(|e| masked(&e))?;
        serde_json::to_value(v0728::CallToolResult::from(result))
            .map_err(|e| masked(&McpError::internal(e.to_string())))
    })
}

// ---- deferred tasks (`#[tool(task, defer_task)]`) ------------------------------

/// A tool call, validated, as it runs.
pub(super) type CallFuture = BoxFuture<'static, McpResult<neutral::CallToolResult>>;

/// The call-augmenting extensions `ctx`'s client declared: the ones that may
/// take a deferred call when its handler starts the task.
pub(super) fn declared_augmenters(
    extensions: &[Arc<dyn Extension>],
    ctx: &RequestContext,
) -> Vec<Arc<dyn Extension>> {
    extensions
        .iter()
        .filter(|ext| ext.augments_calls() && ctx.supports_extension(ext.id()))
        .cloned()
        .collect()
}

/// What a deferred call needs to become a task part-way through.
pub(super) struct Deferral {
    /// Filled by the extension that takes the call; shared with the
    /// handler's `ctx.task`, client handle and progress reporter.
    pub(super) slot: TaskSlot,
    /// The handler's `ctx.task.start()`.
    pub(super) start: oneshot::Receiver<StartRequest>,
    /// The call's own cancellation: the request's until the task starts,
    /// the task's from then on.
    pub(super) cancel: CancellationToken,
    /// Who may take it ([`declared_augmenters`]).
    pub(super) extensions: Vec<Arc<dyn Extension>>,
}

/// How a deferred call's synchronous part ended.
pub(super) enum Deferred {
    /// An extension took the call: its answer (`CreateTaskResult`).
    Started(JsonRpcMessage),
    /// The handler finished without becoming a task.
    Finished(McpResult<neutral::CallToolResult>),
}

/// Run a deferred call until it finishes or its handler starts the task.
///
/// On `start`, the handler is suspended inside it. The running call moves
/// into a [`CallRunner`] and is offered to the extensions as a fresh call
/// would be; the one that takes it answers the request and runs the rest as
/// the task. If none does, the call carries on here, synchronously.
pub(super) async fn run_deferred(
    mut call: CallFuture,
    deferral: Deferral,
    req: &JsonRpcRequest,
    ctx: &RequestContext,
    shared: &super::Shared,
    tool: &Arc<neutral::Tool>,
) -> Deferred {
    let Deferral {
        slot,
        mut start,
        cancel,
        extensions,
    } = deferral;
    let mut asked = false;
    loop {
        tokio::select! {
            result = &mut call => return Deferred::Finished(result),
            // Until the task starts, cancelling the request cancels the call.
            () = ctx.cancellation.cancelled(), if !cancel.is_cancelled() => cancel.cancel(),
            request = &mut start, if !asked => {
                asked = true;
                // Dropping `decided` answers too: `start` returns `false`.
                let Ok(decided) = request else { continue };
                if cancel.is_cancelled() {
                    continue;
                }
                let cell = Arc::new(Mutex::new(Some(call)));
                for ext in &extensions {
                    let run = deferred_runner(&cell, cancel.clone(), slot.clone(), ctx)
                        .with_cancellation_grace(shared.handler_grace());
                    if let Some(response) = ext
                        .augment_call(CallAugmentRequest {
                            request: req.clone(),
                            context: ctx.clone(),
                            run,
                            tool: Arc::clone(tool),
                        })
                        .await
                    {
                        let _ = decided.send(());
                        return Deferred::Started(response);
                    }
                }
                // No extension took it, so the runners it was offered in were
                // dropped unrun and the call is still in the cell.
                let Some(taken) = cell.lock().take() else {
                    return Deferred::Finished(Err(McpError::internal(
                        "a deferred call was lost while being offered as a task",
                    )));
                };
                call = taken;
                let _ = decided.send(());
            }
        }
    }
}

/// A [`CallRunner`] for a deferred call that is already running: it carries
/// the call on from where `start` suspended it.
fn deferred_runner(
    cell: &Arc<Mutex<Option<CallFuture>>>,
    cancel: CancellationToken,
    slot: TaskSlot,
    ctx: &RequestContext,
) -> CallRunner {
    let cell = Arc::clone(cell);
    let call = async move {
        let taken = cell.lock().take();
        match taken {
            Some(call) => call.await,
            None => Err(McpError::internal("a deferred call ran twice")),
        }
    };
    CallRunner::new(render(call, ctx), cancel).with_task_slot(slot)
}
