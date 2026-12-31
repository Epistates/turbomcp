//! HTTP client hardening, SSE conformance, recovery, keep-alive, and direct
//! concurrent request dispatch tests.

#![cfg(all(feature = "http-client", feature = "http-server"))]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;
use turbomcp_core::{
    Extensions, Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, McpResult,
    ProtocolVersion, RequestId,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, Server, VersionDispatcher,
    WithTools,
};
use turbomcp_service::{CancellationToken, Serve, Transport, TransportFailure, WireVersion};
use turbomcp_transport_http::{
    BearerSource, Http, HttpClientLimits, HttpClientTransport, HttpConfig, Zeroizing,
};

async fn serve_router(app: Router) -> (SocketAddr, CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await;
    });
    (addr, shutdown)
}

fn draft_request(id: i64, method: &str, params: Value) -> JsonRpcRequest {
    let mut obj = params.as_object().cloned().unwrap_or_default();
    obj.insert(
        "_meta".into(),
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }),
    );
    JsonRpcRequest::new(id, method, Some(Value::Object(obj)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateless_2026_07_28_never_persists_session_or_opens_get_or_deletes() {
    #[derive(Default)]
    struct Spy {
        get_count: AtomicUsize,
        delete_count: AtomicUsize,
        seen_session_headers: Mutex<Vec<Option<String>>>,
    }
    let spy = Arc::new(Spy::default());

    let app = Router::new()
        .route(
            "/mcp",
            post(
                |State(spy): State<Arc<Spy>>, headers: HeaderMap, body: String| async move {
                    spy.seen_session_headers.lock().push(
                        headers
                            .get("mcp-session-id")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    );
                    let req: Value = serde_json::from_str(&body).unwrap();
                    let id = req["id"].clone();
                    let mut resp = (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2026-07-28",
                                "capabilities": {},
                                "serverInfo": { "name": "mock", "version": "1" },
                            }
                        })
                        .to_string(),
                    )
                        .into_response();
                    // Volunteer a sticky-proxy Mcp-Session-Id header on 2026-07-28!
                    resp.headers_mut().insert(
                        "mcp-session-id",
                        HeaderValue::from_static("volunteered-sid"),
                    );
                    resp
                },
            )
            .get(|State(spy): State<Arc<Spy>>| async move {
                spy.get_count.fetch_add(1, Ordering::SeqCst);
                StatusCode::METHOD_NOT_ALLOWED
            })
            .delete(|State(spy): State<Arc<Spy>>| async move {
                spy.delete_count.fetch_add(1, Ordering::SeqCst);
                StatusCode::METHOD_NOT_ALLOWED
            }),
        )
        .with_state(Arc::clone(&spy));

    let (addr, shutdown) = serve_router(app).await;
    let mut transport = HttpClientTransport::new(format!("http://{addr}/mcp")).unwrap();

    // 1. server/discover on 2026-07-28 receives volunteered Mcp-Session-Id.
    transport
        .send_with(
            JsonRpcMessage::Request(draft_request(1, "server/discover", json!({}))),
            Extensions::new(),
        )
        .await
        .unwrap();
    let _ = transport.recv_with().await.unwrap().unwrap();

    // 2. Follow-up tools/list must NOT attach Mcp-Session-Id.
    transport
        .send_with(
            JsonRpcMessage::Request(draft_request(2, "tools/list", json!({}))),
            Extensions::new(),
        )
        .await
        .unwrap();
    let _ = transport.recv_with().await.unwrap().unwrap();

    // 3. close() must NOT issue DELETE on 2026-07-28.
    transport.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        spy.get_count.load(Ordering::SeqCst),
        0,
        "no GET on 2026-07-28"
    );
    assert_eq!(
        spy.delete_count.load(Ordering::SeqCst),
        0,
        "no DELETE on 2026-07-28"
    );
    assert_eq!(
        *spy.seen_session_headers.lock(),
        vec![None, None],
        "no Mcp-Session-Id sent on 2026-07-28"
    );
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_initialize_does_not_persist_session_id_or_open_get() {
    #[derive(Default)]
    struct Spy {
        get_count: AtomicUsize,
        delete_count: AtomicUsize,
        seen_sessions: Mutex<Vec<Option<String>>>,
    }
    let spy = Arc::new(Spy::default());

    let app = Router::new()
        .route(
            "/mcp",
            post(
                |State(spy): State<Arc<Spy>>, headers: HeaderMap, body: String| async move {
                    spy.seen_sessions.lock().push(
                        headers
                            .get("mcp-session-id")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    );
                    let req: Value = serde_json::from_str(&body).unwrap();
                    let mut resp = (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "error": { "code": -32602, "message": "rejected" }
                        })
                        .to_string(),
                    )
                        .into_response();
                    resp.headers_mut()
                        .insert("mcp-session-id", HeaderValue::from_static("rejected-sid"));
                    resp
                },
            )
            .get(|State(spy): State<Arc<Spy>>| async move {
                spy.get_count.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            })
            .delete(|State(spy): State<Arc<Spy>>| async move {
                spy.delete_count.fetch_add(1, Ordering::SeqCst);
                StatusCode::NO_CONTENT
            }),
        )
        .with_state(Arc::clone(&spy));

    let (addr, shutdown) = serve_router(app).await;
    let mut transport = HttpClientTransport::new(format!("http://{addr}/mcp")).unwrap();

    let init = JsonRpcRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        })),
    );
    transport
        .send_with(JsonRpcMessage::Request(init), Extensions::new())
        .await
        .unwrap();
    let (msg, _) = transport.recv_with().await.unwrap().unwrap();
    assert!(matches!(msg, JsonRpcMessage::Response(r) if r.error.is_some()));

    transport.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(spy.get_count.load(Ordering::SeqCst), 0);
    assert_eq!(spy.delete_count.load(Ordering::SeqCst), 0);
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_empty_id_clears_cursor_and_trailing_cr_delivers_response() {
    #[derive(Default)]
    struct Spy {
        resume_ids: Mutex<Vec<String>>,
    }
    let spy = Arc::new(Spy::default());

    let app = Router::new()
        .route(
            "/mcp",
            post(|body: String| async move {
                let req: Value = serde_json::from_str(&body).unwrap();
                let id = req["id"].as_i64().unwrap();
                if id == 1 {
                    // Sets id: 17, then explicitly clears it via empty `id:`, then drops stream
                    // without delivering the final response → client must NOT attempt GET resume!
                    let sse = "id: 17\ndata:\n\nid:\ndata:\n\n";
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                        .into_response();
                }
                // id == 2: CR-only SSE stream ending with trailing lone `\r` at EOF.
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "result": { "ok": true }
                });
                let sse = format!("data: {payload}\r\r");
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    sse,
                )
                    .into_response()
            })
            .get(
                |State(spy): State<Arc<Spy>>, headers: HeaderMap| async move {
                    if let Some(last) = headers.get("last-event-id").and_then(|v| v.to_str().ok()) {
                        spy.resume_ids.lock().push(last.to_owned());
                    }
                    StatusCode::METHOD_NOT_ALLOWED
                },
            ),
        )
        .with_state(Arc::clone(&spy));

    let (addr, shutdown) = serve_router(app).await;
    let mut transport = HttpClientTransport::new(format!("http://{addr}/mcp")).unwrap();

    // 1. Cleared cursor must yield StreamLost immediately without calling GET with stale id 17.
    let mut facts = Extensions::new();
    facts.insert(WireVersion(ProtocolVersion::V2025_11_25));
    transport
        .send_with(
            JsonRpcMessage::Request(JsonRpcRequest::new(1, "ping", None)),
            facts.clone(),
        )
        .await
        .unwrap();
    let (_, resp_facts) = transport.recv_with().await.unwrap().unwrap();
    assert!(
        matches!(
            resp_facts.get::<TransportFailure>(),
            Some(TransportFailure::StreamLost)
        ),
        "expected StreamLost when cursor was cleared"
    );
    assert!(
        spy.resume_ids.lock().is_empty(),
        "must not resume with cleared id: {:?}",
        *spy.resume_ids.lock()
    );

    // 2. Trailing lone `\r` at EOF delivers the JSON-RPC response cleanly.
    transport
        .send_with(
            JsonRpcMessage::Request(JsonRpcRequest::new(2, "ping", None)),
            facts,
        )
        .await
        .unwrap();
    let (msg, _) = transport.recv_with().await.unwrap().unwrap();
    let JsonRpcMessage::Response(resp) = msg else {
        panic!("expected response, got {msg:?}");
    };
    assert_eq!(resp.result, Some(json!({ "ok": true })));

    transport.close().await.unwrap();
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_json_error_body_snippet_and_content_length_precheck() {
    let app = Router::new().route(
        "/mcp",
        post(|body: String| async move {
            let req: Value = serde_json::from_str(&body).unwrap();
            let id = req["id"].as_i64().unwrap();
            if id == 1 {
                // Non-JSON plain-text 400 with control characters.
                return (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "text/plain")],
                    "Session ID is required\r\n\x1b[31mextra",
                )
                    .into_response();
            }
            // id == 2: 200 OK with Content-Length larger than max_response_bytes.
            let oversized = "x".repeat(4096);
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CONTENT_LENGTH, "4096"),
                ],
                oversized,
            )
                .into_response()
        }),
    );

    let (addr, shutdown) = serve_router(app).await;
    let mut limits = HttpClientLimits::default();
    limits.max_response_bytes = 512;
    limits.max_error_response_bytes = 1024;
    let mut transport = HttpClientTransport::new(format!("http://{addr}/mcp"))
        .unwrap()
        .with_limits(limits);

    // 1. Plain-text 400 snippet is sanitized and surfaced in HttpFailure.message.
    transport
        .send_with(
            JsonRpcMessage::Request(draft_request(1, "ping", json!({}))),
            Extensions::new(),
        )
        .await
        .unwrap();
    let (_, facts) = transport.recv_with().await.unwrap().unwrap();
    let Some(TransportFailure::Http(failure)) = facts.get::<TransportFailure>() else {
        panic!("expected TransportFailure::Http, got {facts:?}");
    };
    assert_eq!(failure.status, 400);
    assert!(
        failure.message.contains("Session ID is required"),
        "expected snippet in message: {}",
        failure.message
    );
    assert!(
        !failure.message.contains('\r')
            && !failure.message.contains('\n')
            && !failure.message.contains('\x1b'),
        "control chars must be escaped: {}",
        failure.message
    );

    // 2. Content-Length > max_response_bytes rejected upfront.
    transport
        .send_with(
            JsonRpcMessage::Request(draft_request(2, "ping", json!({}))),
            Extensions::new(),
        )
        .await
        .unwrap();
    let (msg, _) = transport.recv_with().await.unwrap().unwrap();
    let JsonRpcMessage::Response(resp) = msg else {
        panic!("expected error response");
    };
    assert!(
        resp.error
            .as_ref()
            .is_some_and(|e| e.message.contains("limit exceeded")),
        "expected body limit error: {resp:?}"
    );

    transport.close().await.unwrap();
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_sse_eof_drain_reuses_http1_keep_alive_connection() {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::service::TowerToHyperService;
    use tower::ServiceExt as _;

    let accepts = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();

    let app = Router::new().route(
        "/mcp",
        post(|body: String| async move {
            let req: Value = serde_json::from_str(&body).unwrap();
            let id = req["id"].clone();
            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } });
            let sse = format!("data: {reply}\n\n");
            // Stream chunked response so HTTP/1.1 ends with trailing `0\r\n\r\n`.
            let stream = futures::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(sse))]);
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }),
    );

    let accept_count = Arc::clone(&accepts);
    let stop = shutdown.clone();
    tokio::spawn(async move {
        let http = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
        loop {
            let (tcp, _) = tokio::select! {
                () = stop.cancelled() => break,
                res = listener.accept() => match res {
                    Ok(pair) => pair,
                    Err(_) => break,
                }
            };
            accept_count.fetch_add(1, Ordering::SeqCst);
            let app = app.clone();
            let http = http.clone();
            tokio::spawn(async move {
                let svc = tower::service_fn(move |req| app.clone().oneshot(req));
                let _ = http
                    .serve_connection(TokioIo::new(tcp), TowerToHyperService::new(svc))
                    .await;
            });
        }
    });

    let transport = HttpClientTransport::new(format!("http://{addr}/mcp")).unwrap();
    let direct = transport.direct_requester();
    for i in 1..=5 {
        let (resp, _) = direct
            .send_request(&draft_request(i, "ping", json!({})), &Extensions::new())
            .await
            .unwrap();
        assert!(resp.error.is_none(), "{resp:?}");
        // Let hyper's background connection task return the idle HTTP/1.1
        // socket to the pool even under heavy instrumentation (e.g. llvm-cov).
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "all 5 sequential POST SSE calls should reuse 1 HTTP/1.1 keep-alive TCP connection"
    );

    transport.close().await.unwrap();
    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinitialize_rejects_sse_jsonrpc_error_and_resume_404_heals_session() {
    #[derive(Default)]
    struct MockState {
        init_calls: AtomicUsize,
        fail_reinit_with_sse_error: AtomicBool,
        seen_post_sessions: Mutex<Vec<Option<String>>>,
    }
    let state = Arc::new(MockState::default());

    let app = Router::new()
        .route(
            "/mcp",
            post(
                |State(st): State<Arc<MockState>>, headers: HeaderMap, body: String| async move {
                    let req: Value = serde_json::from_str(&body).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let sid = headers
                        .get("mcp-session-id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    match method {
                        "initialize" => {
                            let n = st.init_calls.fetch_add(1, Ordering::SeqCst) + 1;
                            if n == 2 && st.fail_reinit_with_sse_error.load(Ordering::SeqCst) {
                                // 200 OK text/event-stream carrying a JSON-RPC error + Mcp-Session-Id!
                                let err_sse = format!(
                                    "data: {}\n\n",
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": req["id"],
                                        "error": { "code": -32602, "message": "init denied" }
                                    })
                                );
                                let mut resp = (
                                    StatusCode::OK,
                                    [(header::CONTENT_TYPE, "text/event-stream")],
                                    err_sse,
                                )
                                    .into_response();
                                resp.headers_mut().insert(
                                    "mcp-session-id",
                                    HeaderValue::from_static("bad-reinit-sid"),
                                );
                                return resp;
                            }
                            let new_sid = format!("sid-{n}");
                            let mut resp = (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "application/json")],
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req["id"],
                                    "result": {
                                        "protocolVersion": "2025-11-25",
                                        "capabilities": {},
                                        "serverInfo": { "name": "mock", "version": "1" },
                                    }
                                })
                                .to_string(),
                            )
                                .into_response();
                            resp.headers_mut()
                                .insert("mcp-session-id", HeaderValue::from_str(&new_sid).unwrap());
                            resp
                        }
                        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                        "drop_with_cursor" => {
                            st.seen_post_sessions.lock().push(sid);
                            // Prime SSE event with cursor + fast retry, then disconnect before response.
                            (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "text/event-stream")],
                                "id: stream:1\nretry: 100\ndata:\n\n",
                            )
                                .into_response()
                        }
                        "ping" => {
                            st.seen_post_sessions.lock().push(sid);
                            (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "application/json")],
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": req["id"],
                                    "result": {}
                                })
                                .to_string(),
                            )
                                .into_response()
                        }
                        _ => StatusCode::BAD_REQUEST.into_response(),
                    }
                },
            )
            .get(|headers: HeaderMap| async move {
                if headers.contains_key("last-event-id") {
                    // Simulate expired session during SSE resume!
                    return StatusCode::NOT_FOUND.into_response();
                }
                StatusCode::METHOD_NOT_ALLOWED.into_response()
            }),
        )
        .with_state(Arc::clone(&state));

    let (addr, shutdown) = serve_router(app).await;

    // Part A: Resume 404 triggers recover_session immediately so the next ping uses sid-2!
    let transport = HttpClientTransport::new(format!("http://{addr}/mcp")).unwrap();
    let direct = transport.direct_requester();
    let init = JsonRpcRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        })),
    );
    let (resp, _) = direct
        .send_request(&init, &Extensions::new())
        .await
        .unwrap();
    assert!(resp.error.is_none());

    let mut legacy_facts = Extensions::new();
    legacy_facts.insert(WireVersion(ProtocolVersion::V2025_11_25));
    let (_resp, facts) = direct
        .send_request(
            &JsonRpcRequest::new(2, "drop_with_cursor", None),
            &legacy_facts,
        )
        .await
        .unwrap();
    assert!(matches!(
        facts.get::<TransportFailure>(),
        Some(TransportFailure::StreamLost)
    ));
    // Next request must already carry recovered `sid-2` without hitting another 404!
    let (resp, _) = direct
        .send_request(&JsonRpcRequest::new(3, "ping", None), &legacy_facts)
        .await
        .unwrap();
    assert!(resp.error.is_none());
    let seen = state.seen_post_sessions.lock().clone();
    assert_eq!(
        seen,
        vec![Some("sid-1".to_owned()), Some("sid-2".to_owned())],
        "resume 404 must heal session immediately"
    );
    transport.close().await.unwrap();

    // Part B: reinitialize rejects JSON-RPC error embedded inside an SSE body.
    state.init_calls.store(0, Ordering::SeqCst);
    state
        .fail_reinit_with_sse_error
        .store(true, Ordering::SeqCst);
    state.seen_post_sessions.lock().clear();

    let transport2 = HttpClientTransport::new(format!("http://{addr}/mcp")).unwrap();
    let direct2 = transport2.direct_requester();
    let _ = direct2
        .send_request(&init, &Extensions::new())
        .await
        .unwrap();
    let _ = direct2
        .send_request(
            &JsonRpcRequest::new(10, "drop_with_cursor", None),
            &legacy_facts,
        )
        .await
        .unwrap();
    // Because reinitialize saw the SSE JSON-RPC error, it must NOT have committed `bad-reinit-sid`!
    let _ = direct2
        .send_request(&JsonRpcRequest::new(11, "ping", None), &legacy_facts)
        .await
        .unwrap();
    let seen2 = state.seen_post_sessions.lock().clone();
    assert_eq!(
        seen2.last().cloned().flatten().as_deref(),
        Some("sid-1"),
        "failed SSE reinitialize must not commit bad-reinit-sid: {seen2:?}"
    );

    transport2.close().await.unwrap();
    shutdown.cancel();
}

#[derive(Clone)]
struct DirectDemoServer {
    cancelled: Arc<AtomicBool>,
    started: Arc<Notify>,
}

impl McpServerCore for DirectDemoServer {
    fn server_info(&self) -> Implementation {
        Implementation::new("direct-demo", "0.1.0")
    }
}

impl WithTools for DirectDemoServer {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("echo", json!({"type": "object"})),
            neutral::Tool::new("progress_echo", json!({"type": "object"})),
            neutral::Tool::new("mrtr_ask", json!({"type": "object"})),
            neutral::Tool::new("hang", json!({"type": "object"})),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        match params.name.as_str() {
            "echo" => {
                let n = params
                    .arguments
                    .get("n")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                Ok(neutral::CallToolResult::text(format!("val-{n}")))
            }
            "progress_echo" => {
                ctx.progress.report(1.0, Some(2.0), Some("halfway")).await;
                Ok(neutral::CallToolResult::text("done-with-progress"))
            }
            "mrtr_ask" => {
                let answer = ctx
                    .client
                    .elicit(
                        "confirm",
                        neutral::ElicitParams::new(
                            "confirm",
                            json!({"type": "object", "properties": {"ok": {"type": "boolean"}}}),
                        ),
                    )
                    .await?;
                Ok(neutral::CallToolResult::text(format!("{answer:?}")))
            }
            "hang" => {
                self.started.notify_waiters();
                ctx.base.cancellation.cancelled().await;
                self.cancelled.store(true, Ordering::SeqCst);
                Err(turbomcp_core::McpError::internal("cancelled"))
            }
            other => Err(turbomcp_core::McpError::tool_not_found(other)),
        }
    }
}

struct ChallengeBearer {
    token: parking_lot::Mutex<Option<String>>,
    challenges: AtomicUsize,
}

#[async_trait::async_trait]
impl BearerSource for ChallengeBearer {
    async fn bearer(&self) -> Option<Zeroizing<String>> {
        self.token.lock().clone().map(Zeroizing::new)
    }

    async fn on_challenge(
        &self,
        status: u16,
        _header: Option<&str>,
        _rejected: Option<&str>,
    ) -> Result<bool, String> {
        if status == 401 {
            self.challenges.fetch_add(1, Ordering::SeqCst);
            *self.token.lock() = Some("good-secret".to_owned());
            return Ok(true);
        }
        Ok(false)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_requester_supports_concurrency_auth_sessions_sse_mrtr_and_cancellation() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let started = Arc::new(Notify::new());
    let demo = DirectDemoServer {
        cancelled: Arc::clone(&cancelled),
        started: Arc::clone(&started),
    };

    let auth = Arc::new(turbomcp_auth::StaticBearerAuthenticator::from_token(
        "good-secret",
        "tester",
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let server = Server::new(VersionDispatcher::new(
        demo,
        MethodRouter::new().with_tools(),
    ));
    let serving = tokio::spawn(
        Http::listener(listener)
            .with_config(
                HttpConfig::new()
                    .with_authenticator(auth)
                    .with_shutdown(shutdown.clone()),
            )
            .serve(server),
    );

    let bearer = Arc::new(ChallengeBearer {
        token: parking_lot::Mutex::new(None),
        challenges: AtomicUsize::new(0),
    });
    let mut transport = HttpClientTransport::new(format!("http://{addr}/mcp"))
        .unwrap()
        .with_bearer_source(Arc::clone(&bearer) as Arc<dyn BearerSource>);
    let direct = transport.direct_requester();

    // `subscriptions/listen` must opt out of direct dispatch.
    let listen = draft_request(999, "subscriptions/listen", json!({}));
    assert!(
        direct
            .try_send_direct(&listen, &Extensions::new())
            .is_none()
    );

    // 1. Concurrent 2026-07-28 requests + auth challenge recovery.
    let mut set = tokio::task::JoinSet::new();
    for i in 1..=24i64 {
        let d = direct.clone();
        set.spawn(async move {
            let req = draft_request(
                i,
                "tools/call",
                json!({ "name": "echo", "arguments": { "n": i } }),
            );
            let (resp, _) = d.send_request(&req, &Extensions::new()).await.unwrap();
            assert!(resp.error.is_none(), "req {i} failed: {resp:?}");
            assert_eq!(
                resp.result.unwrap()["content"][0]["text"],
                format!("val-{i}")
            );
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
    assert!(
        bearer.challenges.load(Ordering::SeqCst) >= 1,
        "bearer 401 challenge should have fired and retried"
    );

    // 2. MRTR `input_required` round-trip over direct dispatch.
    let mrtr_req = JsonRpcRequest::new(
        100,
        "tools/call",
        Some(json!({
            "name": "mrtr_ask",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": { "elicitation": { "form": {} } },
            }
        })),
    );
    let (mrtr_resp, _) = direct
        .send_request(&mrtr_req, &Extensions::new())
        .await
        .unwrap();
    assert!(mrtr_resp.error.is_none(), "{mrtr_resp:?}");
    assert_eq!(
        mrtr_resp.result.as_ref().unwrap()["resultType"],
        "input_required",
        "MRTR input_required should work over direct dispatch: {mrtr_resp:?}"
    );

    // 3. Cancellation on 2026-07-28: dropping the direct future cancels the server handler!
    let notified = started.notified();
    let hang_req = draft_request(
        101,
        "tools/call",
        json!({ "name": "hang", "arguments": {} }),
    );
    let d_cancel = direct.clone();
    let hang_task = tokio::spawn(async move {
        let _ = d_cancel.send_request(&hang_req, &Extensions::new()).await;
    });
    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("hang tool should start");
    hang_task.abort();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("dropping direct future must cancel server handler on 2026-07-28");

    // 4. Stateful 2025-11-25 session + SSE inline progress delivered via inbound channel
    // while final response returns directly!
    let init = JsonRpcRequest::new(
        200,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "direct-stateful", "version": "1" },
        })),
    );
    let (init_resp, _) = direct
        .send_request(&init, &Extensions::new())
        .await
        .unwrap();
    assert!(init_resp.error.is_none(), "{init_resp:?}");

    let mut legacy = Extensions::new();
    legacy.insert(WireVersion(ProtocolVersion::V2025_11_25));
    transport
        .send_with(
            JsonRpcMessage::Notification(JsonRpcNotification::new(
                "notifications/initialized",
                None,
            )),
            legacy.clone(),
        )
        .await
        .unwrap();

    let prog_req = JsonRpcRequest::new(
        201,
        "tools/call",
        Some(json!({
            "name": "progress_echo",
            "arguments": {},
            "_meta": { "progressToken": "tok-1" }
        })),
    );
    let (prog_resp, _) = direct.send_request(&prog_req, &legacy).await.unwrap();
    assert_eq!(
        prog_resp.result.unwrap()["content"][0]["text"],
        "done-with-progress"
    );
    // The mid-flight progress notification must have arrived on `transport.recv_with()`!
    let (inbound_msg, inbound_facts) =
        tokio::time::timeout(Duration::from_secs(2), transport.recv_with())
            .await
            .expect("progress notification should reach inbound stream")
            .unwrap()
            .unwrap();
    assert_eq!(inbound_msg.method(), Some("notifications/progress"));
    assert_eq!(
        inbound_facts.get::<turbomcp_service::RelatedRequest>(),
        Some(&turbomcp_service::RelatedRequest(RequestId::from(201)))
    );

    transport.close().await.unwrap();
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
