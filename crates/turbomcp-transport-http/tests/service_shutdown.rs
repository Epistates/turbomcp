//! Shutting down an endpoint mounted with `service()`: the app that serves
//! it can close its listen streams and wait for its work, as `Http` does.

#![cfg(feature = "http-server")]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use turbomcp_core::{Implementation, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, Server, VersionDispatcher,
    WithTools,
};
use turbomcp_transport_http::{HttpConfig, HttpService, service};

/// A tool that takes a while, and says when it has finished.
#[derive(Clone)]
struct Slow(Arc<AtomicBool>);

impl McpServerCore for Slow {
    fn server_info(&self) -> Implementation {
        Implementation::new("slow", "0.1.0")
    }
}

impl WithTools for Slow {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "slow",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.0.store(true, Ordering::SeqCst);
        Ok(neutral::CallToolResult::text("done"))
    }
}

fn app(config: HttpConfig) -> (HttpService, Arc<AtomicBool>) {
    let finished = Arc::new(AtomicBool::new(false));
    let server = Server::new(VersionDispatcher::new(
        Slow(Arc::clone(&finished)),
        MethodRouter::new().with_tools(),
    ));
    (service(server, config), finished)
}

fn post(body: &Value, extra: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body.to_string())).unwrap()
}

/// SSE events from `body` until one carries a JSON-RPC message; its JSON.
async fn next_message(body: &mut turbomcp_transport_http::HttpBody, buffer: &mut String) -> Value {
    loop {
        while let Some(end) = buffer.find("\n\n") {
            let event: String = buffer.drain(..end + 2).collect();
            let data: String = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .collect();
            if !data.is_empty() {
                return serde_json::from_str(&data).unwrap();
            }
        }
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .expect("an SSE frame should arrive")
            .expect("stream open")
            .expect("frame ok");
        if let Some(data) = frame.data_ref() {
            buffer.push_str(&String::from_utf8_lossy(data));
        }
    }
}

/// `shutdown` answers a live listen with its closing result, then ends the
/// stream: an app serving the endpoint itself had no way to, short of
/// reaching for the server handle and the token separately.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_a_listen_stream_with_its_result() {
    let (app, _) = app(HttpConfig::new());
    let listen = json!({
        "jsonrpc": "2.0", "id": 7, "method": "subscriptions/listen",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
            "notifications": { "toolsListChanged": true },
        }
    });
    let resp = app
        .clone()
        .oneshot(post(
            &listen,
            &[
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "subscriptions/listen"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut buffer = String::new();
    let ack = next_message(&mut body, &mut buffer).await;
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");

    let shutting_down = tokio::spawn(app.shutdown());
    let closed = next_message(&mut body, &mut buffer).await;
    assert_eq!(closed["id"], 7);
    assert_eq!(closed["result"]["resultType"], "complete");
    let end = tokio::time::timeout(Duration::from_secs(5), body.frame()).await;
    assert!(matches!(end, Ok(None)), "the stream ends: {end:?}");
    tokio::time::timeout(Duration::from_secs(5), shutting_down)
        .await
        .expect("shutdown finishes")
        .unwrap();
}

/// `shutdown` waits for a session's call that outlived its response (its
/// client went away, and a session's call runs on) before it returns, so
/// the app doesn't exit with work cut off halfway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_a_call_whose_client_went_away() {
    let (app, finished) = app(HttpConfig::new().with_sse_upgrade_after(Duration::from_millis(20)));
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        }
    });
    let resp = app.clone().oneshot(post(&init, &[])).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let call = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "slow", "arguments": {} }
    });
    let resp = app
        .clone()
        .oneshot(post(
            &call,
            &[
                ("mcp-session-id", sid.as_str()),
                ("mcp-protocol-version", "2025-11-25"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // The client hangs up while the call is still working.
    drop(resp);
    assert!(!finished.load(Ordering::SeqCst));

    tokio::time::timeout(Duration::from_secs(10), app.shutdown())
        .await
        .expect("shutdown finishes within its drain timeout");
    assert!(
        finished.load(Ordering::SeqCst),
        "shutdown returned before the call finished"
    );
}
