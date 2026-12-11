//! Requests in flight are shared fairly: one caller holds only its share of
//! the admission pool, abandoned calls included.

#![cfg(feature = "http-server")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::ServiceExt;
use turbomcp_core::{Implementation, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, Server, VersionDispatcher,
    WithTools,
};
use turbomcp_transport_http::{HttpConfig, HttpService, service};

/// `wait` answers once the test lets it through.
#[derive(Clone)]
struct Gated(Arc<Semaphore>);

impl McpServerCore for Gated {
    fn server_info(&self) -> Implementation {
        Implementation::new("gated", "0.1.0")
    }
}

impl WithTools for Gated {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "wait",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        self.0.acquire().await.unwrap().forget();
        Ok(neutral::CallToolResult::text("through"))
    }
}

fn app(gate: &Arc<Semaphore>) -> HttpService {
    let server = Server::new(VersionDispatcher::new(
        Gated(Arc::clone(gate)),
        MethodRouter::new().with_tools(),
    ));
    service(
        server,
        HttpConfig::new()
            .with_max_in_flight(4)
            .with_max_in_flight_per_client(2)
            .with_sse_upgrade_after(Duration::from_millis(20)),
    )
}

/// A POST of `body` from `ip`, on `session` if there is one.
fn post(ip: [u8; 4], body: &Value, session: Option<&str>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(session) = session {
        request = request
            .header("mcp-session-id", session)
            .header("mcp-protocol-version", "2025-11-25");
    }
    let mut request = request.body(Body::from(body.to_string())).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((ip, 40_000))));
    request
}

const A: [u8; 4] = [192, 0, 2, 1];
const B: [u8; 4] = [192, 0, 2, 2];

fn wait_call(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": "wait", "arguments": {} }
    })
}

/// One caller starts slow calls on a session and hangs up on each. A
/// session's call runs on, holding its place in the admission pool, and
/// one global pool let that caller fill it: every other caller got `503`
/// until the calls finished. It now holds only its share, and gets the
/// share back as its calls end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_caller_cannot_hold_every_request_slot() {
    let gate = Arc::new(Semaphore::new(0));
    let app = app(&gate);
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        }
    });
    let resp = app.clone().oneshot(post(A, &init, None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    // A response holds its request's place until it has been read.
    drop(resp);

    // A starts calls and hangs up on each, until it is refused.
    let mut started = 0;
    let refusal = loop {
        let resp = app
            .clone()
            .oneshot(post(A, &wait_call(started + 1), Some(&sid)))
            .await
            .unwrap();
        if resp.status() != StatusCode::OK {
            break resp.status();
        }
        drop(resp);
        started += 1;
        assert!(started <= 4, "never refused");
    };
    assert_eq!(started, 2, "A holds its share");
    assert_eq!(refusal, StatusCode::TOO_MANY_REQUESTS);

    // B is still served.
    let list = json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/list", "params": {} });
    let resp = app
        .clone()
        .oneshot(post(B, &list, Some(&sid)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "another caller is served");

    // A's calls end, and its share comes back.
    gate.add_permits(2);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            gate.add_permits(1);
            let resp = app
                .clone()
                .oneshot(post(A, &wait_call(100), Some(&sid)))
                .await
                .unwrap();
            if resp.status() == StatusCode::OK {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("A is served again once its calls end");
}
