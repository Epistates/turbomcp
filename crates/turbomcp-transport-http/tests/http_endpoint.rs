//! The HTTP half of serving one server over either transport: the same hand-written
//! `McpServerCore + WithTools` server that stdio drives is reachable over the
//! Streamable HTTP endpoint — `server/discover`, `tools/list`, `tools/call` —
//! plus the transport's guards (Origin, body limit, 405 on GET, parse error).
//!
//! Tests drive the configured `turbomcp_transport_http::HttpService` via `tower::ServiceExt::oneshot`,
//! so no socket is bound.

#![cfg(feature = "http-server")]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use turbomcp_core::{Implementation, McpResult, ProtocolVersion};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_transport_http::{HttpConfig, service};

#[derive(Clone)]
struct Calculator;

impl McpServerCore for Calculator {
    fn server_info(&self) -> Implementation {
        Implementation::new("calculator", "0.1.0")
    }
}

impl WithTools for Calculator {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "add",
            json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let a = params
            .arguments
            .get("a")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let b = params
            .arguments
            .get("b")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        Ok(neutral::CallToolResult::text((a + b).to_string()))
    }
}

const DRAFT_META: &str = r#"{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

/// A server that serves only `2026-07-28`, which has no sessions.
#[derive(Clone)]
struct ModernOnly;

impl McpServerCore for ModernOnly {
    fn server_info(&self) -> Implementation {
        Implementation::new("modern-only", "0.1.0")
    }

    fn supported_versions(&self) -> &'static [ProtocolVersion] {
        &[ProtocolVersion::V2026_07_28]
    }
}

fn app(config: HttpConfig) -> turbomcp_transport_http::HttpService {
    let dispatcher = VersionDispatcher::new(Calculator, MethodRouter::new().with_tools());
    service(dispatcher, config)
}

fn post(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

/// A draft-enveloped request POST with its required mirrored headers
/// (`MCP-Protocol-Version`, `Mcp-Method`, and `Mcp-Name` when applicable).
fn draft_post(body: &str, method: &str, name: Option<&str>) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", method);
    if let Some(name) = name {
        req = req.header("Mcp-Name", name);
    }
    req.body(Body::from(body.to_owned())).unwrap()
}

async fn body_json(resp: axum::http::Response<turbomcp_transport_http::HttpBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn discover_list_and_call_over_http() {
    // discover — stateless-wire only, so it carries that wire's envelope
    let resp = app(HttpConfig::new())
        .oneshot(draft_post(
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{"_meta":{DRAFT_META}}}}}"#
            ),
            "server/discover",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let v = body_json(resp).await;
    // Identity is in the result's `_meta` on the frozen `2026-07-28`.
    assert_eq!(
        v["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "calculator"
    );

    // tools/list (modern, version in _meta + mirrored headers)
    let resp = app(HttpConfig::new())
        .oneshot(draft_post(
            &format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{"_meta":{DRAFT_META}}}}}"#
            ),
            "tools/list",
            None,
        ))
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert_eq!(v["result"]["tools"][0]["name"], "add");

    // tools/call → 2 + 40 = 42
    let resp = app(HttpConfig::new())
        .oneshot(draft_post(
            &format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"add","arguments":{{"a":2,"b":40}},"_meta":{DRAFT_META}}}}}"#
            ),
            "tools/call",
            Some("add"),
        ))
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert_eq!(v["result"]["content"][0]["text"], "42");
    assert_eq!(v["result"]["isError"], false);
}

/// A legacy session on `app`, for requests that need one.
async fn legacy_session(app: &turbomcp_transport_http::HttpService) -> String {
    let init = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
    let resp = app.clone().oneshot(post(init)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned()
}

fn in_session(mut request: Request<Body>, sid: &str) -> Request<Body> {
    request
        .headers_mut()
        .insert("mcp-session-id", sid.parse().unwrap());
    request
}

#[tokio::test]
async fn notification_yields_202_no_body() {
    let app = app(HttpConfig::new());
    let sid = legacy_session(&app).await;
    let resp = app
        .oneshot(in_session(
            post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            &sid,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.is_empty());
}

#[tokio::test]
async fn malformed_body_is_400_parse_error() {
    let resp = app(HttpConfig::new())
        .oneshot(post("{not json}"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert_eq!(v["error"]["code"], -32700);
    assert!(
        v.get("id").is_none(),
        "no id could be read, so none is sent"
    );
}

/// Well-formed JSON that isn't a valid request is an Invalid Request, not a
/// parse error, and it names the request whose id was readable: a client
/// multiplexing requests can't correlate an error that doesn't.
#[tokio::test]
async fn an_invalid_envelope_is_400_invalid_request_with_its_id() {
    let resp = app(HttpConfig::new())
        .oneshot(post(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/list","params":"nope"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert_eq!(v["error"]["code"], -32600);
    assert_eq!(v["id"], 7);
}

/// Draft transport rule: an unimplemented RPC method answers HTTP 404 with the
/// JSON-RPC `-32601` body (not a 200), so plain-HTTP callers see the miss.
#[tokio::test]
async fn draft_unknown_method_is_http_404_with_32601_body() {
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"does/not/exist","params":{{"_meta":{DRAFT_META}}}}}"#
    );
    let resp = app(HttpConfig::new())
        .oneshot(draft_post(&body, "does/not/exist", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["error"]["code"], -32601);

    // The same miss on the legacy wire stays HTTP 200 (errors ride the body).
    let legacy = r#"{"jsonrpc":"2.0","id":2,"method":"does/not/exist","params":{}}"#;
    let app = app(HttpConfig::new());
    let sid = legacy_session(&app).await;
    let resp = app.oneshot(in_session(post(legacy), &sid)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["error"]["code"], -32601);
}

#[tokio::test]
async fn get_is_405_until_subscriptions() {
    let req = || {
        Request::builder()
            .method("GET")
            .header("accept", "text/event-stream")
            .uri("/mcp")
            .body(Body::empty())
            .unwrap()
    };
    // Dual-stack endpoint requires `Mcp-Session-Id` on GET (400 without it).
    let resp = app(HttpConfig::new()).oneshot(req()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // A 2026-07-28-only endpoint has no GET stream and answers 405 (`Allow: POST`).
    let resp = service(
        turbomcp_server::Server::new(VersionDispatcher::new(ModernOnly, MethodRouter::new())),
        HttpConfig::new(),
    )
    .oneshot(req())
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(resp.headers().get(header::ALLOW).unwrap(), "POST");
}

#[tokio::test]
async fn disallowed_origin_is_rejected() {
    // Default policy: an Origin that isn't allowlisted is forbidden.
    let req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "https://evil.example.com")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#,
        ))
        .unwrap();
    let resp = app(HttpConfig::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn allowlisted_origin_passes() {
    let req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "https://app.example.com")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "server/discover")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        ))
        .unwrap();
    let config = HttpConfig::new().with_allowed_origin("https://app.example.com");
    let resp = app(config).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn disallowed_host_is_rejected() {
    // With a Host allowlist, a spoofed Host is forbidden — DNS-rebinding defense
    // in depth (covers non-browser clients that don't send an Origin).
    let req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, "evil.example.com")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#,
        ))
        .unwrap();
    let config = HttpConfig::new().with_allowed_host("mcp.example.com");
    let resp = app(config).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// RFC 9112 §3.2: "A server MUST respond with a 400 (Bad Request) status
/// code to any HTTP/1.1 request message that lacks a Host header field and
/// to any request message that contains more than one Host header field
/// line". Two `Host` lines are a request two readers can take two ways,
/// allowlist or not.
#[tokio::test]
async fn a_repeated_host_is_400_with_or_without_an_allowlist() {
    for config in [
        HttpConfig::new(),
        HttpConfig::new().with_allowed_host("mcp.example.com"),
    ] {
        let req = Request::builder()
            .method("POST")
            .header("accept", "application/json, text/event-stream")
            .uri("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::HOST, "mcp.example.com")
            .header(header::HOST, "evil.example.com")
            .body(Body::from(
                r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#,
            ))
            .unwrap();
        let resp = app(config).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn allowlisted_host_passes() {
    let req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::HOST, "mcp.example.com")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", "server/discover")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        ))
        .unwrap();
    let config = HttpConfig::new().with_allowed_host("mcp.example.com");
    let resp = app(config).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn oversized_body_is_413() {
    let big = "x".repeat(2048);
    let body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{"pad":"{big}"}}}}"#
    );
    let config = HttpConfig::new().with_max_body_bytes(512);
    let resp = app(config).oneshot(post(&body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

/// A `#[tool]` body that panics must still answer its POST with `-32603`
/// rather than tearing down the connection with no response. Covers the
/// lazy-upgrade dispatch path (`tools/call`), where the call future is polled
/// from both the inline arm and the upgraded SSE stream.
#[tokio::test]
async fn a_panicking_tool_answers_with_an_internal_error() {
    #[derive(Clone)]
    struct Exploding;

    impl McpServerCore for Exploding {
        fn server_info(&self) -> Implementation {
            Implementation::new("exploding", "0.1.0")
        }
    }

    impl WithTools for Exploding {
        async fn list_tools(
            &self,
            _ctx: &ListToolsContext,
            _params: neutral::ListParams,
        ) -> McpResult<neutral::ListToolsResult> {
            Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
                "boom",
                json!({"type": "object"}),
            )]))
        }

        async fn call_tool(
            &self,
            _ctx: &CallToolContext,
            _params: neutral::CallToolParams,
        ) -> McpResult<neutral::CallToolResult> {
            panic!("tool exploded")
        }
    }

    let app = || {
        let dispatcher = VersionDispatcher::new(Exploding, MethodRouter::new().with_tools());
        service(dispatcher, HttpConfig::new())
    };

    let resp = app()
        .oneshot(draft_post(
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"boom","arguments":{{}},"_meta":{DRAFT_META}}}}}"#
            ),
            "tools/call",
            Some("boom"),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["id"], 1);
    assert_eq!(v["error"]["code"], -32603);
    // The panic payload belongs in the log, not on the wire.
    assert!(
        !v["error"]["message"].as_str().unwrap().contains("exploded"),
        "leaked panic payload: {v}"
    );

    // The endpoint keeps serving afterwards.
    let resp = app()
        .oneshot(draft_post(
            &format!(r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{"_meta":{DRAFT_META}}}}}"#),
            "tools/list",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["result"]["tools"][0]["name"], "boom");
}

/// The health check answers without auth or Origin, and reports draining
/// once shutdown begins so a load balancer stops routing here first.
#[tokio::test]
async fn the_health_check_reports_ok_then_draining() {
    let shutdown = turbomcp_service::CancellationToken::new();
    let app = app(HttpConfig::new()
        .with_health_check("/healthz")
        .with_shutdown(shutdown.clone()));
    let get = || {
        Request::builder()
            .method("GET")
            .uri("/healthz")
            .body(Body::empty())
            .unwrap()
    };
    let ok = app.clone().oneshot(get()).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(body_json(ok).await["status"], "ok");
    shutdown.cancel();
    let draining = app.oneshot(get()).await.unwrap();
    assert_eq!(draining.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(draining).await["status"], "draining");
}

/// The endpoint path is literal: one the router would read as a pattern is
/// refused where it's configured, not by a panic inside the router later
/// (`:x`, `*x`) or a route that matches more than the one path (`{x}`).
#[test]
fn an_endpoint_path_that_reads_as_a_pattern_is_refused() {
    for pattern in ["/mcp/:tenant", "/mcp/*rest", "/mcp/{tenant}"] {
        let refused = std::panic::catch_unwind(|| HttpConfig::new().with_path(pattern));
        assert!(refused.is_err(), "{pattern} was taken");
    }
    let _ = HttpConfig::new().with_path("/api/v1/mcp");
}
