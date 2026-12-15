//! A handler reads the JSON-RPC `id` of the request it serves from
//! `RequestContext.request_id`, on the stateless draft wire and inside a
//! stateful `2025-11-25` session alike.

use serde_json::{Value, json};
use tower::{Service, ServiceExt};
use turbomcp_core::{Implementation, JsonRpcMessage, JsonRpcRequest, McpRequest, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, LegacySessionAdapter, ListToolsContext, McpServerCore, MethodRouter,
    VersionDispatcher, WithTools,
};
use turbomcp_service::ProtocolError;

/// A tool that answers with the request id it saw, as JSON (or `"none"`).
#[derive(Clone)]
struct IdEcho;

impl McpServerCore for IdEcho {
    fn server_info(&self) -> Implementation {
        Implementation::new("id-echo", "0.1.0")
    }
}

impl WithTools for IdEcho {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "id-echo",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let seen = ctx.base.request_id.as_ref().map_or_else(
            || "none".to_owned(),
            |id| serde_json::to_string(id).expect("an id serializes"),
        );
        Ok(neutral::CallToolResult::text(seen))
    }
}

async fn call<S>(svc: &mut S, msg: impl Into<McpRequest>) -> Option<JsonRpcMessage>
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>, Error = ProtocolError>,
{
    svc.ready()
        .await
        .expect("service ready")
        .call(msg.into())
        .await
        .expect("service call")
}

fn text_of(resp: Option<JsonRpcMessage>) -> String {
    let Some(JsonRpcMessage::Response(r)) = resp else {
        panic!("expected a response, got {resp:?}");
    };
    let result: Value = r.result.expect("ok result");
    result["content"][0]["text"]
        .as_str()
        .expect("text content")
        .to_owned()
}

fn draft_call(id: impl Into<turbomcp_core::RequestId>) -> JsonRpcRequest {
    JsonRpcRequest::new(
        id,
        "tools/call",
        Some(json!({
            "name": "id-echo",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        })),
    )
}

#[tokio::test]
async fn a_draft_handler_sees_its_request_id() {
    let mut svc = VersionDispatcher::new(IdEcho, MethodRouter::new().with_tools());
    assert_eq!(text_of(call(&mut svc, draft_call(41)).await), "41");
    assert_eq!(
        text_of(call(&mut svc, draft_call("call-abc")).await),
        r#""call-abc""#
    );
}

#[tokio::test]
async fn a_session_handler_sees_its_request_id() {
    let mut svc = LegacySessionAdapter::new(VersionDispatcher::new(
        IdEcho,
        MethodRouter::new().with_tools(),
    ));
    let init = JsonRpcRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0" },
        })),
    );
    assert!(matches!(
        call(&mut svc, init).await,
        Some(JsonRpcMessage::Response(_))
    ));
    let note = turbomcp_core::JsonRpcNotification::new("notifications/initialized", None);
    assert!(call(&mut svc, note).await.is_none());

    let req = JsonRpcRequest::new(7, "tools/call", Some(json!({ "name": "id-echo" })));
    assert_eq!(text_of(call(&mut svc, req).await), "7");
}

#[test]
fn a_context_built_outside_a_request_has_no_id() {
    let ctx = turbomcp_core::RequestContext::default();
    assert_eq!(ctx.request_id, None);
    let ctx = ctx.with_request_id(9.into());
    assert_eq!(ctx.request_id, Some(9.into()));
}
