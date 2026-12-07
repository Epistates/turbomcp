//! Draft Tasks extension augmentation (SEP-2663): offering a `tools/call` to
//! call-augmenting extensions and preparing the underlying call as a
//! [`CallRunner`] the extension can spawn.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;

use turbomcp_core::{
    CancellationToken, JsonRpcError, JsonRpcMessage, JsonRpcRequest, McpError, ProtocolVersion,
    RequestContext, RequestId,
};
use turbomcp_protocol::methods;
use turbomcp_protocol::v2026_07_28::types as v0728;

use crate::context::CallToolContext;
use crate::extension::{CallAugmentRequest, CallRunner, Extension};
use crate::mrtr::ClientHandle;
use crate::progress::ProgressReporter;
use crate::router::MethodRouter;
use crate::task_handle::{TaskHandle, TaskSlot};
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
    let mask = crate::masking::enabled(&ctx.extensions);
    let future: BoxFuture<'static, Result<Value, JsonRpcError>> = Box::pin(async move {
        match fut {
            None => Err(wire_error(&McpError::method_not_found(
                methods::request::TOOLS_CALL,
            ))),
            Some(f) => match f.await {
                Ok(result) => serde_json::to_value(v0728::CallToolResult::from(
                    contract
                        .0
                        .output(contract.1.as_ref(), result)
                        .map_err(|e| crate::masking::mask_jsonrpc_error(wire_error(&e), mask))?,
                ))
                .map_err(|e| {
                    crate::masking::mask_jsonrpc_error(
                        wire_error(&McpError::internal(e.to_string())),
                        mask,
                    )
                }),
                Err(e) => Err(crate::masking::mask_jsonrpc_error(wire_error(&e), mask)),
            },
        }
    });
    CallRunner::new(future, cancel).with_task_slot(slot)
}
