//! Legacy (`2025-11-25`) inline bidirectional elicitation over a byte pipe:
//! the handler's `ctx.client.elicit(…)` goes out as a real
//! `elicitation/create` request on the same connection, the handler blocks,
//! and the client's response routes back to it.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    McpResult, RequestId,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, LegacySessionAdapter, ListToolsContext, McpServerCore, MethodRouter,
    ServerConfig, VersionDispatcher, WithTools,
};
use turbomcp_service::{ServeConfig, Transport, serve_with};

struct MockTransport {
    inbound: mpsc::Receiver<JsonRpcMessage>,
    outbound: mpsc::UnboundedSender<JsonRpcMessage>,
}

impl Transport for MockTransport {
    type Error = std::io::Error;

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        self.outbound
            .send(msg)
            .map_err(|_| std::io::Error::other("outbound closed"))
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        Ok(self.inbound.recv().await)
    }

    async fn close(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Clone)]
struct Confirmer;

impl McpServerCore for Confirmer {
    fn server_info(&self) -> Implementation {
        Implementation::new("confirmer", "0.1.0")
    }
}

impl WithTools for Confirmer {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "deploy",
            serde_json::json!({"type":"object"}),
        )]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let outcome = ctx
            .client
            .elicit(
                "confirm",
                neutral::ElicitParams::new(
                    format!("Run {}?", params.name),
                    json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } }),
                ),
            )
            .await?;
        Ok(neutral::CallToolResult::text(format!(
            "confirmed={}",
            outcome.accepted()
        )))
    }
}

struct Pipe {
    in_tx: mpsc::Sender<JsonRpcMessage>,
    out_rx: mpsc::UnboundedReceiver<JsonRpcMessage>,
    driver: tokio::task::JoinHandle<Result<(), turbomcp_service::ProtocolError>>,
}

fn spawn_pipe() -> Pipe {
    spawn_pipe_with(ServerConfig::new())
}

fn spawn_pipe_with(config: ServerConfig) -> Pipe {
    let service = LegacySessionAdapter::new(VersionDispatcher::with_config(
        Confirmer,
        MethodRouter::new().with_tools(),
        config,
    ));
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let transport = MockTransport {
        inbound: in_rx,
        outbound: out_tx,
    };
    let driver = tokio::spawn(serve_with(transport, service, ServeConfig::default()));
    Pipe {
        in_tx,
        out_rx,
        driver,
    }
}

async fn recv(rx: &mut mpsc::UnboundedReceiver<JsonRpcMessage>) -> JsonRpcMessage {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a frame should arrive")
        .expect("pipe open")
}

async fn handshake(p: &mut Pipe, capabilities: Value) {
    let init = JsonRpcRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": capabilities,
            "clientInfo": { "name": "bidi-client", "version": "1" },
        })),
    );
    p.in_tx.send(init.into()).await.unwrap();
    let JsonRpcMessage::Response(r) = recv(&mut p.out_rx).await else {
        panic!("expected initialize response");
    };
    assert!(r.error.is_none());
    p.in_tx
        .send(JsonRpcNotification::new("notifications/initialized", None).into())
        .await
        .unwrap();
}

fn call_frame(id: i64) -> JsonRpcMessage {
    JsonRpcRequest::new(
        id,
        "tools/call",
        Some(json!({ "name": "deploy", "arguments": {} })),
    )
    .into()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_elicitation_round_trip_on_one_pipe() {
    let mut p = spawn_pipe();
    handshake(&mut p, json!({ "elicitation": {} })).await;

    // The call blocks server-side; the next outbound frame is the server's
    // own elicitation/create REQUEST.
    p.in_tx.send(call_frame(2)).await.unwrap();
    let JsonRpcMessage::Request(elicit) = recv(&mut p.out_rx).await else {
        panic!("expected the server-initiated elicitation request");
    };
    assert_eq!(elicit.method, "elicitation/create");
    let params = elicit.params.as_ref().unwrap();
    assert_eq!(params["mode"], "form");
    assert_eq!(params["message"], "Run deploy?");
    assert!(
        matches!(&elicit.id, RequestId::String(s) if s.starts_with("srv-")),
        "server-minted ids are namespaced uuids"
    );

    // Answer it; the original call now completes.
    let answer = JsonRpcResponse::success(
        elicit.id.clone(),
        json!({ "action": "accept", "content": { "ok": true } }),
    );
    p.in_tx.send(answer.into()).await.unwrap();

    let JsonRpcMessage::Response(done) = recv(&mut p.out_rx).await else {
        panic!("expected the tools/call response");
    };
    assert_eq!(done.id, Some(RequestId::from(2i64)));
    let result = done.result.expect("tool result");
    assert_eq!(result["content"][0]["text"], "confirmed=true");

    drop(p.in_tx);
    p.driver.await.unwrap().expect("clean shutdown");
}

/// "When the request has not received a success or error response within the
/// timeout period, the sender SHOULD issue a cancellation notification for
/// that request": the client can take down the question it is still showing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_inline_question_is_cancelled_when_it_times_out() {
    let mut p = spawn_pipe_with(
        ServerConfig::new().with_inline_request_timeout(Duration::from_millis(100)),
    );
    handshake(&mut p, json!({ "elicitation": {} })).await;
    p.in_tx.send(call_frame(2)).await.unwrap();
    let JsonRpcMessage::Request(elicit) = recv(&mut p.out_rx).await else {
        panic!("expected the server-initiated elicitation request");
    };
    // The cancellation goes out on the server-to-client channel and the
    // call's answer on the response path, so they may arrive in either order.
    let (mut cancelled, mut done) = (None, None);
    for _ in 0..2 {
        match recv(&mut p.out_rx).await {
            JsonRpcMessage::Notification(n) => cancelled = Some(n),
            JsonRpcMessage::Response(r) => done = Some(r),
            other => panic!("unexpected frame {other:?}"),
        }
    }
    let cancelled = cancelled.expect("notifications/cancelled for the unanswered question");
    assert_eq!(cancelled.method, "notifications/cancelled");
    assert_eq!(
        cancelled.params.expect("params")["requestId"],
        json!(elicit.id)
    );
    assert_eq!(
        done.expect("the tools/call response").id,
        Some(RequestId::from(2i64))
    );

    drop(p.in_tx);
    p.driver.await.unwrap().expect("clean shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_error_answer_fails_the_handler_not_the_connection() {
    let mut p = spawn_pipe();
    handshake(&mut p, json!({ "elicitation": {} })).await;

    p.in_tx.send(call_frame(2)).await.unwrap();
    let JsonRpcMessage::Request(elicit) = recv(&mut p.out_rx).await else {
        panic!("expected the elicitation request");
    };
    let refusal = JsonRpcResponse::error(
        elicit.id.clone(),
        turbomcp_core::JsonRpcError {
            code: -32601,
            message: "no UI available".to_owned(),
            data: None,
        },
    );
    p.in_tx.send(refusal.into()).await.unwrap();

    // The handler's `?` propagated it — the call answers an error response
    // (trait-level errors are protocol errors; `isError` conversion is the
    // macro layer's job) — and the connection keeps serving.
    let JsonRpcMessage::Response(done) = recv(&mut p.out_rx).await else {
        panic!("expected the tools/call response");
    };
    let err = done.error.expect("handler error propagates");
    assert!(err.message.contains("no UI available"), "got: {err:?}");

    p.in_tx
        .send(JsonRpcRequest::new(3, "ping", None).into())
        .await
        .unwrap();
    let JsonRpcMessage::Response(pong) = recv(&mut p.out_rx).await else {
        panic!("expected pong");
    };
    assert_eq!(pong.id, Some(RequestId::from(3i64)));

    drop(p.in_tx);
    p.driver.await.unwrap().expect("clean shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeclared_capability_refuses_to_elicit() {
    let mut p = spawn_pipe();
    // The client declared NO elicitation capability.
    handshake(&mut p, json!({})).await;

    p.in_tx.send(call_frame(2)).await.unwrap();
    // No elicitation request may be sent. `-32021` is a 2026-07-28 code no
    // 2025-11-25 client knows, and capabilities are fixed at `initialize`
    // there, so the tool reports the missing capability as a tool failure the
    // model can read.
    let JsonRpcMessage::Response(done) = recv(&mut p.out_rx).await else {
        panic!("expected the tools/call response, not a server request");
    };
    assert!(
        done.error.is_none(),
        "a tool-level failure, not a JSON-RPC error"
    );
    let result = done.result.expect("a tool result");
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("elicitation"), "{text}");

    drop(p.in_tx);
    p.driver.await.unwrap().expect("clean shutdown");
}

/// A client that declared only `elicitation.url` cannot render a form. The
/// handshake used to round-trip the capabilities through a generated type that
/// dropped empty sub-objects, so `{"url":{}}` arrived as `{}` (which means
/// "form only") and the server sent the form anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_url_only_client_is_not_sent_a_form() {
    let mut p = spawn_pipe();
    handshake(&mut p, json!({ "elicitation": { "url": {} } })).await;

    p.in_tx.send(call_frame(2)).await.unwrap();
    let JsonRpcMessage::Response(done) = recv(&mut p.out_rx).await else {
        panic!("a form went to a client that declared only URL mode");
    };
    let result = done.result.expect("a tool result");
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("elicitation.form"), "{text}");

    drop(p.in_tx);
    p.driver.await.unwrap().expect("clean shutdown");
}

/// A person answering an elicitation is not the handler running: the call's
/// time limit stops while the call waits for its client, so a form that
/// takes longer to fill in than the limit doesn't cancel the call under
/// the person filling it in. The time the handler itself runs still counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_call_limit_stops_while_the_client_answers() {
    let mut p = spawn_pipe_with(ServerConfig::new().with_call_timeout(Duration::from_millis(200)));
    handshake(&mut p, json!({ "elicitation": {} })).await;
    p.in_tx.send(call_frame(2)).await.unwrap();
    let JsonRpcMessage::Request(elicit) = recv(&mut p.out_rx).await else {
        panic!("expected the server-initiated elicitation request");
    };
    // Longer than the limit: the person reads the question.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let answer = JsonRpcResponse::success(
        elicit.id.clone(),
        json!({ "action": "accept", "content": { "ok": true } }),
    );
    p.in_tx.send(answer.into()).await.unwrap();
    let JsonRpcMessage::Response(done) = recv(&mut p.out_rx).await else {
        panic!("expected the tools/call response");
    };
    assert_eq!(done.id, Some(RequestId::from(2i64)));
    assert!(done.error.is_none(), "{:?}", done.error);
    assert_eq!(
        done.result.expect("tool result")["content"][0]["text"],
        "confirmed=true"
    );

    drop(p.in_tx);
    p.driver.await.unwrap().expect("clean shutdown");
}
