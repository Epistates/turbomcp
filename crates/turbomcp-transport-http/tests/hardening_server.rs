//! Server-side transport security and lifecycle hardening tests:
//! - header-body smuggling validation on notifications, `initialize`, and unsolicited `Mcp-Name`
//! - unconditional duplicate singleton header rejection across POST/GET/DELETE
//! - session `DELETE` close races (pre-header 404, immediate SSE abort, `session_close_grace`)
//! - periodic idle-session sweeper inside `Http::serve`
//! - non-loopback unauthenticated bind refusal and explicit opt-in

#![cfg(feature = "http-server")]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::ServiceExt;
use turbomcp_core::{Implementation, McpResult, codes};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, Server, VersionDispatcher,
    WithTools,
};
use turbomcp_service::{CancellationToken, Serve};
use turbomcp_transport_http::{Http, HttpConfig, HttpService, service};

#[derive(Clone)]
struct SlowServer {
    started: Arc<Notify>,
    cleaned_up: Arc<AtomicBool>,
    cleanup_delay: Duration,
    emit_progress: bool,
}

impl SlowServer {
    fn new(cleanup_delay: Duration, emit_progress: bool) -> Self {
        Self {
            started: Arc::new(Notify::new()),
            cleaned_up: Arc::new(AtomicBool::new(false)),
            cleanup_delay,
            emit_progress,
        }
    }
}

impl McpServerCore for SlowServer {
    fn server_info(&self) -> Implementation {
        Implementation::new("slow", "0.1.0")
    }
}

impl WithTools for SlowServer {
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
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        if self.emit_progress {
            ctx.progress.report(1.0, Some(10.0), Some("working")).await;
        }
        self.started.notify_waiters();
        ctx.base.cancellation.cancelled().await;
        if !self.cleanup_delay.is_zero() {
            tokio::time::sleep(self.cleanup_delay).await;
        }
        self.cleaned_up.store(true, Ordering::SeqCst);
        Err(turbomcp_core::McpError::internal("cancelled"))
    }
}

fn post(body: Value, headers: &[(&str, &str)]) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

async fn json_body(resp: axum::http::Response<turbomcp_transport_http::HttpBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("JSON-RPC error body")
}

async fn init_legacy(app: &HttpService) -> String {
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" },
        }
    });
    let resp = app.clone().oneshot(post(init, &[])).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let resp = app
        .clone()
        .oneshot(post(
            initialized,
            &[
                ("mcp-session-id", sid.as_str()),
                ("mcp-protocol-version", "2025-11-25"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    sid
}

#[tokio::test]
async fn duplicate_singleton_headers_are_rejected_unconditionally_on_post_get_delete() {
    for with_store in [true, false] {
        let server = Server::new(VersionDispatcher::new(
            SlowServer::new(Duration::ZERO, false),
            MethodRouter::new().with_tools(),
        ));
        let config = if with_store {
            HttpConfig::new()
        } else {
            HttpConfig::new().without_event_store()
        };
        let app = service(server, config);
        let sid = init_legacy(&app).await;

        let modern_list = json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/list",
            "params": { "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            }}
        });

        // Duplicate MCP-Protocol-Version, Mcp-Session-Id (even on modern wire!),
        // and Last-Event-ID on POST all return 400 + HEADER_MISMATCH echoing id.
        for dup_headers in [
            vec![
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-protocol-version", "2025-11-25"),
                ("mcp-method", "tools/list"),
            ],
            vec![
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "tools/list"),
                ("mcp-session-id", "a"),
                ("mcp-session-id", "b"),
            ],
            vec![
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "tools/list"),
                ("last-event-id", "s:1"),
                ("last-event-id", "s:2"),
            ],
        ] {
            let resp = app
                .clone()
                .oneshot(post(modern_list.clone(), &dup_headers))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "with_store={with_store} headers={dup_headers:?}"
            );
            let body = json_body(resp).await;
            assert_eq!(body["id"], 11);
            assert_eq!(
                body["error"]["code"],
                codes::HEADER_MISMATCH,
                "must return HEADER_MISMATCH, not UNSUPPORTED_PROTOCOL_VERSION: {body}"
            );
        }

        // Duplicate Last-Event-ID / MCP-Protocol-Version / Mcp-Session-Id on GET
        // (even with `without_event_store()`) and DELETE.
        for method in ["GET", "DELETE"] {
            for dup_pair in [
                ("mcp-protocol-version", ("2025-11-25", "2025-06-18")),
                ("mcp-session-id", (sid.as_str(), "other")),
                ("last-event-id", ("e:1", "e:2")),
            ] {
                let mut builder = Request::builder().method(method).uri("/mcp");
                if method == "GET" {
                    builder = builder.header(header::ACCEPT, "text/event-stream");
                }
                if dup_pair.0 != "mcp-session-id" {
                    builder = builder.header("mcp-session-id", sid.as_str());
                }
                builder = builder
                    .header(dup_pair.0, dup_pair.1.0)
                    .header(dup_pair.0, dup_pair.1.1);
                let resp = app
                    .clone()
                    .oneshot(builder.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::BAD_REQUEST,
                    "with_store={with_store} method={method} dup={}",
                    dup_pair.0
                );
                let body = json_body(resp).await;
                assert_eq!(body["error"]["code"], codes::HEADER_MISMATCH);
            }
        }
    }
}

#[tokio::test]
async fn header_smuggling_on_notification_initialize_and_unsolicited_name_rejected() {
    let app = service(
        Server::new(VersionDispatcher::new(
            SlowServer::new(Duration::ZERO, false),
            MethodRouter::new().with_tools(),
        )),
        HttpConfig::new(),
    );

    // Forged Mcp-Method on notification is rejected with 400 + HEADER_MISMATCH.
    let note = json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 1 }
    });
    let resp = app
        .clone()
        .oneshot(post(
            note,
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/call"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert_eq!(body["error"]["code"], codes::HEADER_MISMATCH);

    // Contradicting MCP-Protocol-Version on initialize is rejected with 400 + HEADER_MISMATCH.
    let init = json!({
        "jsonrpc": "2.0", "id": 5, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        }
    });
    let resp = app
        .clone()
        .oneshot(post(
            init.clone(),
            &[("MCP-Protocol-Version", "2025-06-18")],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert_eq!(body["id"], 5);
    assert_eq!(body["error"]["code"], codes::HEADER_MISMATCH);

    // Unsolicited Mcp-Name on tools/list is rejected with 400 + HEADER_MISMATCH.
    let list = json!({
        "jsonrpc": "2.0", "id": 6, "method": "tools/list",
        "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }}
    });
    let resp = app
        .oneshot(post(
            list,
            &[
                ("MCP-Protocol-Version", "2026-07-28"),
                ("Mcp-Method", "tools/list"),
                ("Mcp-Name", "spoofed_tool"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert_eq!(body["id"], 6);
    assert_eq!(body["error"]["code"], codes::HEADER_MISMATCH);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_returns_404_for_pre_header_inflight_and_awaits_handler_cleanup_before_204() {
    for with_store in [true, false] {
        let slow = SlowServer::new(Duration::from_millis(80), false);
        let started = Arc::clone(&slow.started);
        let cleaned_up = Arc::clone(&slow.cleaned_up);
        let config = if with_store {
            HttpConfig::new()
        } else {
            HttpConfig::new().without_event_store()
        }
        .with_sse_upgrade_after(Duration::from_secs(30))
        .with_session_close_grace(Duration::from_secs(2));
        let app = service(
            Server::new(VersionDispatcher::new(
                slow,
                MethodRouter::new().with_tools(),
            )),
            config,
        );
        let sid = init_legacy(&app).await;

        let call = json!({
            "jsonrpc": "2.0", "id": 42, "method": "tools/call",
            "params": { "name": "slow", "arguments": {} }
        });
        let notified = started.notified();
        let calling = tokio::spawn(app.clone().oneshot(post(
            call,
            &[
                ("mcp-session-id", sid.as_str()),
                ("mcp-protocol-version", "2025-11-25"),
            ],
        )));
        tokio::time::timeout(Duration::from_secs(2), notified)
            .await
            .expect("handler should start");

        // Send DELETE while the call is still in-flight (before headers flush).
        let del = Request::builder()
            .method("DELETE")
            .uri("/mcp")
            .header("mcp-session-id", sid.as_str())
            .header("mcp-protocol-version", "2025-11-25")
            .body(Body::empty())
            .unwrap();
        let del_resp = app.clone().oneshot(del).await.unwrap();
        assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);
        assert!(
            cleaned_up.load(Ordering::SeqCst),
            "with_store={with_store}: DELETE must await in-flight handler cleanup before 204"
        );

        let call_resp = tokio::time::timeout(Duration::from_secs(2), calling)
            .await
            .expect("in-flight POST should resolve")
            .unwrap()
            .unwrap();
        assert_eq!(
            call_resp.status(),
            StatusCode::NOT_FOUND,
            "with_store={with_store}: pre-header DELETE must yield 404, never 200 empty SSE"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_aborts_already_streaming_request_stream_immediately() {
    let slow = SlowServer::new(Duration::from_millis(20), true);
    let started = Arc::clone(&slow.started);
    let app = service(
        Server::new(VersionDispatcher::new(
            slow,
            MethodRouter::new().with_tools(),
        )),
        HttpConfig::new()
            .without_event_store()
            .with_sse_upgrade_after(Duration::from_secs(30)),
    );
    let sid = init_legacy(&app).await;

    let call = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {
            "name": "slow",
            "arguments": {},
            "_meta": { "progressToken": "p-1" }
        }
    });
    let notified = started.notified();
    let resp = app
        .clone()
        .oneshot(post(
            call,
            &[
                ("mcp-session-id", sid.as_str()),
                ("mcp-protocol-version", "2025-11-25"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/event-stream");
    let _ = tokio::time::timeout(Duration::from_secs(2), notified).await;

    let body_task = tokio::spawn(async move { resp.into_body().collect().await });
    let del = Request::builder()
        .method("DELETE")
        .uri("/mcp")
        .header("mcp-session-id", sid.as_str())
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::empty())
        .unwrap();
    let del_resp = app.oneshot(del).await.unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

    tokio::time::timeout(Duration::from_secs(2), body_task)
        .await
        .expect("request_stream must terminate promptly on DELETE")
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_idle_session_sweeper_closes_get_stream_and_expires_session() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let server = Server::new(VersionDispatcher::new(
        SlowServer::new(Duration::ZERO, false),
        MethodRouter::new().with_tools(),
    ));
    let config = HttpConfig::new()
        .with_shutdown(shutdown.clone())
        .with_session_idle_timeout(Some(Duration::from_millis(120)))
        .with_session_sweep_interval(Duration::from_millis(30));
    let serving = tokio::spawn(Http::listener(listener).with_config(config).serve(server));

    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();
    let init = client
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "idle-test", "version": "1" },
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init.status(), 200);
    let sid = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();

    // Open a standalone GET SSE stream on the session and leave it idle.
    let get = client
        .get(&url)
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "2025-11-25")
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 200);

    // The periodic sweeper should close the GET stream once idle_timeout elapses.
    let body = tokio::time::timeout(Duration::from_secs(3), get.bytes())
        .await
        .expect("idle sweeper should close the idle GET SSE stream");
    assert!(body.is_ok());

    // Subsequent POST on the expired session must now return 404.
    let list = client
        .post(&url)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 404);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .expect("server should shut down")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn non_loopback_bind_without_authenticator_is_refused_unless_opted_in() {
    let make_server = || {
        Server::new(VersionDispatcher::new(
            SlowServer::new(Duration::ZERO, false),
            MethodRouter::new().with_tools(),
        ))
    };

    // 1. `Http::bind(0.0.0.0:0)` with default config (no authenticator) fails fast.
    let err = Http::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
        .with_config(HttpConfig::new())
        .serve(make_server())
        .await
        .expect_err("non-loopback unauthenticated bind must be refused");
    assert!(
        err.to_string().contains("non-loopback"),
        "unexpected error: {err}"
    );

    // 2. Pre-bound `0.0.0.0:0` listener without authenticator is also refused.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .unwrap();
    let err = Http::listener(listener)
        .with_config(HttpConfig::new())
        .serve(make_server())
        .await
        .expect_err("pre-bound non-loopback unauthenticated listener must be refused");
    assert!(
        err.to_string().contains("non-loopback"),
        "unexpected error: {err}"
    );

    // 3. Explicit opt-in allows serving and shuts down cleanly.
    let shutdown = CancellationToken::new();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .unwrap();
    shutdown.cancel();
    Http::listener(listener)
        .with_config(
            HttpConfig::new()
                .with_unauthenticated_remote_allowed(true)
                .with_shutdown(shutdown),
        )
        .serve(make_server())
        .await
        .expect("explicit opt-in should allow non-loopback serve");
}
