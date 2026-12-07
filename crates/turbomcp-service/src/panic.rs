//! Turning a panicking handler into a JSON-RPC error response.
//!
//! JSON-RPC requires that every request be answered. A `#[tool]` body that
//! panics would otherwise strand its request: the spawned task dies, and the
//! peer waits out its own timeout with no way to tell a hung server from a
//! buggy one. [`catch_handler_panic`] wraps a dispatch future so the panic
//! becomes a `-32603` response instead — the request fails loudly and the
//! connection stays usable for every other request.
//!
//! Wrap the future where it is *created*, not where it is awaited: the HTTP
//! transport polls the same call future from several places (inline, the
//! lazy SSE upgrade, the upgraded stream), and one wrap at construction covers
//! all of them.
//!
//! This relies on unwinding. Under `panic = "abort"` the process aborts before
//! any of this runs, which is what that profile asks for.

use std::any::Any;
use std::panic::AssertUnwindSafe;

use futures::FutureExt as _;
use turbomcp_core::{JsonRpcMessage, McpRequest, RequestId};

use crate::ProtocolError;

/// Run a dispatch future, converting a panic into an internal-error response.
///
/// `id` is the request's id, or `None` for a notification (nothing to answer,
/// so a panic is logged and swallowed). The panic payload is logged but never
/// put on the wire — it can carry internal detail the peer has no business
/// seeing; the response says only that the handler panicked.
///
/// # Errors
/// The future's own error, passed on; a panic is an `Ok` error response.
pub async fn catch_handler_panic<F>(
    id: Option<RequestId>,
    fut: F,
) -> Result<Option<JsonRpcMessage>, ProtocolError>
where
    F: Future<Output = Result<Option<JsonRpcMessage>, ProtocolError>>,
{
    match catch_panic(fut).await {
        Ok(outcome) => outcome,
        Err(detail) => Ok(panic_reply(id, &detail)),
    }
}

/// Wait for `service` to be ready, a panic in its `poll_ready` (a layer's)
/// becoming an internal error rather than unwinding the caller's task.
///
/// # Errors
/// The service's own readiness error, or [`ProtocolError::Internal`] when
/// `poll_ready` panicked.
pub async fn ready_catching_panics<S>(service: &mut S) -> Result<(), ProtocolError>
where
    S: tower::Service<McpRequest, Error = ProtocolError>,
{
    match catch_panic(futures::future::poll_fn(|cx| service.poll_ready(cx))).await {
        Ok(ready) => ready,
        Err(detail) => {
            tracing::error!(panic = detail, "service panicked in poll_ready");
            Err(ProtocolError::Internal("handler panicked".to_owned()))
        }
    }
}

/// Call a ready `service` with `request`, a panic in `call` itself (a
/// layer's synchronous part) or later in its future becoming the `-32603`
/// answer [`catch_handler_panic`] gives. Build it where the call is made:
/// what it returns can be polled from wherever the answer is awaited.
///
/// # Errors
/// The service's own error, passed on; a panic is an `Ok` error response.
pub fn call_catching_panics<S>(
    service: &mut S,
    id: Option<RequestId>,
    request: McpRequest,
) -> impl Future<Output = Result<Option<JsonRpcMessage>, ProtocolError>> + use<S>
where
    S: tower::Service<McpRequest, Response = Option<JsonRpcMessage>, Error = ProtocolError>,
{
    let call = std::panic::catch_unwind(AssertUnwindSafe(|| service.call(request)));
    async move {
        match call {
            Ok(fut) => catch_handler_panic(id, fut).await,
            Err(payload) => Ok(panic_reply(id, unwind_detail(&*payload))),
        }
    }
}

/// Log a caught panic payload and synthesize the `-32603` error response for
/// a request (or `None` for a notification).
pub(crate) fn panic_reply(id: Option<RequestId>, detail: &str) -> Option<JsonRpcMessage> {
    match id {
        Some(id) => {
            tracing::error!(
                panic = detail,
                request_id = ?id,
                "handler panicked; answering -32603"
            );
            // Built here rather than from a `ProtocolError`, whose internal
            // detail never reaches the client: that the handler panicked is
            // the whole message, and the client is owed it.
            let error = turbomcp_core::JsonRpcError {
                code: turbomcp_core::codes::INTERNAL_ERROR,
                message: "internal error: handler panicked".to_owned(),
                data: None,
            };
            Some(turbomcp_core::JsonRpcResponse::error(id, error).into())
        }
        None => {
            tracing::error!(panic = detail, "handler panicked on a notification");
            None
        }
    }
}

/// Extract a readable message from an arbitrary unwind payload.
pub(crate) fn unwind_detail(payload: &(dyn Any + Send)) -> &str {
    panic_detail(payload)
}

/// Run `fut`, returning the rendered panic payload instead of unwinding.
///
/// The catch is the shared part; the two directions shape the failure
/// differently (a server answers a `ProtocolError`, a client-serving handler a
/// `JsonRpcError`), so each builds its own response from the detail.
///
/// # Errors
/// The rendered panic payload, when `fut` panicked.
pub async fn catch_panic<F>(fut: F) -> Result<F::Output, String>
where
    F: Future,
{
    // `AssertUnwindSafe`: nothing the future borrowed is observed after the
    // unwind — the caller drops its clones and builds a fresh response.
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .map_err(|payload| panic_detail(&*payload).to_owned())
}

/// Best-effort readable form of a panic payload (`panic!` produces a `&str` or
/// a `String`; anything else came from `panic_any`).
fn panic_detail(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>")
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbomcp_core::JsonRpcResponse;

    #[tokio::test]
    async fn a_panicking_request_becomes_an_internal_error() {
        let id = RequestId::from(7i64);
        let out = catch_handler_panic(Some(id.clone()), async { panic!("boom") })
            .await
            .expect("panic is converted, not propagated");

        let Some(JsonRpcMessage::Response(r)) = out else {
            panic!("expected a response");
        };
        assert_eq!(r.id, Some(id));
        let err = r.error.expect("error response");
        assert_eq!(err.code, -32603);
        // The payload ("boom") stays in the log, not on the wire.
        assert!(!err.message.contains("boom"), "leaked payload: {err:?}");
    }

    #[tokio::test]
    async fn a_panicking_notification_is_swallowed() {
        let out = catch_handler_panic(None, async { panic!("boom") })
            .await
            .expect("panic is converted, not propagated");
        assert!(out.is_none());
    }

    #[tokio::test]
    async fn a_normal_outcome_passes_through_untouched() {
        let reply: JsonRpcMessage =
            JsonRpcResponse::success(RequestId::from(1i64), serde_json::json!("ok")).into();
        let out = catch_handler_panic(Some(RequestId::from(1i64)), async { Ok(Some(reply)) })
            .await
            .unwrap();
        assert!(matches!(out, Some(JsonRpcMessage::Response(_))));

        let err = catch_handler_panic(Some(RequestId::from(1i64)), async {
            Err(ProtocolError::Internal("real error".to_owned()))
        })
        .await;
        assert!(matches!(err, Err(ProtocolError::Internal(_))));
    }

    #[tokio::test]
    async fn a_non_string_payload_still_answers() {
        let out = catch_handler_panic(Some(RequestId::from(2i64)), async {
            std::panic::panic_any(42u32)
        })
        .await
        .expect("panic is converted, not propagated");
        assert!(matches!(out, Some(JsonRpcMessage::Response(_))));
    }
}
