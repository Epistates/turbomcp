//! What the endpoint answers when it refuses, and on which wire: a 2026-07-28
//! request ignores a session header, an endpoint without sessions answers
//! `GET`/`DELETE` with `405`, a message with neither a session nor the
//! stateless envelope is a `400`, and every refusal carries a JSON-RPC body a
//! client can classify.

#![cfg(feature = "http-server")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use turbomcp_core::{Implementation, McpResult, ProtocolVersion, codes};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_transport_http::{HttpConfig, service};

#[derive(Clone)]
struct Plain;

impl McpServerCore for Plain {
    fn server_info(&self) -> Implementation {
        Implementation::new("plain", "0.1.0")
    }
}

impl WithTools for Plain {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("ok"))
    }
}

fn app(config: HttpConfig) -> turbomcp_transport_http::HttpService {
    let dispatcher = VersionDispatcher::new(Plain, MethodRouter::new().with_tools());
    let terminator = dispatcher.session_terminator();
    service(
        dispatcher,
        config.with_session_terminator(Arc::new(terminator)),
    )
}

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

fn modern_only_app() -> turbomcp_transport_http::HttpService {
    let dispatcher =
        turbomcp_server::Server::new(VersionDispatcher::new(ModernOnly, MethodRouter::new()));
    service(dispatcher, HttpConfig::new())
}

fn post(body: Value, headers: &[(&str, &str)]) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("accept", "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

fn modern_list(id: i64) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/list",
        "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }}
    })
}

const MODERN: [(&str, &str); 2] = [
    ("MCP-Protocol-Version", "2026-07-28"),
    ("Mcp-Method", "tools/list"),
];

async fn json_body(resp: axum::http::Response<turbomcp_transport_http::HttpBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("a JSON-RPC body")
}

async fn legacy_session(app: &turbomcp_transport_http::HttpService) -> String {
    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "t", "version": "1" },
        }
    });
    let resp = app.clone().oneshot(post(init, &[])).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned()
}

/// "An `Mcp-Session-Id` header on a request: ignore it." A dual-era client
/// (or a gateway replaying a sticky header) that sends a stale one with a
/// 2026-07-28 request used to get a bodiless `404`, which the spec's own
/// fallback reads as a legacy HTTP+SSE server.
#[tokio::test]
async fn a_modern_request_ignores_a_stale_session_header() {
    let mut headers = MODERN.to_vec();
    headers.push(("mcp-session-id", "long-gone"));
    let resp = app(HttpConfig::new())
        .oneshot(post(modern_list(1), &headers))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_body(resp).await;
    assert!(v["result"]["tools"].is_array(), "{v}");
}

/// A server that serves only 2026-07-28 "SHOULD respond ... HTTP GET or
/// DELETE to the MCP endpoint: respond with `405 Method Not Allowed`", with a
/// body a modern client recognizes.
#[tokio::test]
async fn an_endpoint_without_sessions_refuses_get_and_delete_with_405() {
    let app = modern_only_app();
    for method in ["GET", "DELETE"] {
        let req = Request::builder()
            .method(method)
            .uri("/mcp")
            .header(header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", "anything")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(resp.headers()[header::ALLOW], "POST");
        let v = json_body(resp).await;
        assert!(v["error"]["code"].is_i64(), "{method}: {v}");
    }
}

/// A server that serves only `2026-07-28` refuses a legacy `initialize` at
/// once, naming what it serves, and mints no session: the revision says
/// "do not mint or echo session IDs". The endpoint takes its revisions from
/// the server alone. `HttpConfig` could narrow them apart from the
/// dispatcher, and then a legacy client completed a handshake the
/// dispatcher negotiated, was handed a session, and had every later request
/// refused with `400`.
#[tokio::test]
async fn a_modern_only_server_refuses_initialize_and_mints_no_session() {
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "legacy", "version": "1" },
        }
    });
    let resp = modern_only_app().oneshot(post(init, &[])).await.unwrap();
    assert!(
        resp.headers().get("mcp-session-id").is_none(),
        "no session is minted on an endpoint without sessions"
    );
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_body(resp).await;
    assert_eq!(v["id"], 1);
    assert_eq!(
        v["error"]["code"],
        codes::UNSUPPORTED_PROTOCOL_VERSION,
        "{v}"
    );
    assert_eq!(
        v["error"]["data"]["supported"],
        json!(["2026-07-28"]),
        "the refusal names what the server serves: {v}"
    );
}

/// Neither a session nor the stateless envelope: `400`, echoing the id. It
/// used to be dispatched and answered `200` with an in-band error, which a
/// probe or a gateway counts as a working call.
#[tokio::test]
async fn a_message_with_neither_a_session_nor_the_envelope_is_400() {
    let bare = json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {} });
    let resp = app(HttpConfig::new())
        .oneshot(post(bare, &[]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_body(resp).await;
    assert_eq!(v["id"], 4);
    assert_eq!(v["error"]["code"], codes::NO_ACTIVE_SESSION);
}

/// On an endpoint with no sessions, a request with neither the header nor
/// the envelope is missing the header 2026-07-28 requires: `400` with
/// `-32020`, as Server Validation says, not "initialize a session first",
/// which sends a client to a handshake this server refuses.
#[tokio::test]
async fn a_bare_request_to_a_modern_only_endpoint_is_a_header_mismatch() {
    let bare = json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list", "params": {} });
    let resp = modern_only_app().oneshot(post(bare, &[])).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_body(resp).await;
    assert_eq!(v["id"], 6);
    assert_eq!(v["error"]["code"], codes::HEADER_MISMATCH, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("MCP-Protocol-Version")),
        "{v}"
    );
}

/// `server/discover` is how a client finds out which wire it is on, so it
/// needs no session.
#[tokio::test]
async fn discover_needs_no_session() {
    let discover = json!({ "jsonrpc": "2.0", "id": 5, "method": "server/discover", "params": {
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        },
    } });
    let resp = app(HttpConfig::new())
        .oneshot(post(
            discover,
            &[
                ("mcp-protocol-version", "2026-07-28"),
                ("mcp-method", "server/discover"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_body(resp).await;
    assert!(v.get("error").is_none(), "{v}");
}

/// `server/discover` exists only on 2026-07-28, so one without the `_meta`
/// its params require is malformed there, header or no header: "the server
/// MUST reject it with JSON-RPC error code -32602 ... On HTTP, the response
/// status MUST be 400 Bad Request".
#[tokio::test]
async fn a_bare_discover_is_malformed() {
    let discover = json!({ "jsonrpc": "2.0", "id": 6, "method": "server/discover" });
    let resp = app(HttpConfig::new())
        .oneshot(post(discover, &[]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_body(resp).await;
    assert_eq!(v["id"], 6);
    assert_eq!(v["error"]["code"], codes::INVALID_PARAMS);
}

/// `UnsupportedProtocolVersionError`: "For HTTP, the response status code
/// MUST be `400 Bad Request`", on the session wire too.
#[tokio::test]
async fn an_unsupported_body_version_is_400_on_the_session_wire() {
    let app = app(HttpConfig::new());
    let sid = legacy_session(&app).await;
    let call = json!({
        "jsonrpc": "2.0", "id": 6, "method": "tools/list",
        "params": { "_meta": { "io.modelcontextprotocol/protocolVersion": "1999-01-01" } }
    });
    let resp = app
        .oneshot(post(call, &[("mcp-session-id", &sid)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let v = json_body(resp).await;
    assert_eq!(v["error"]["code"], codes::UNSUPPORTED_PROTOCOL_VERSION);
}

/// An unknown session is `404` with a JSON-RPC body naming the request, not
/// an empty one.
#[tokio::test]
async fn an_unknown_session_is_404_with_a_body() {
    let call = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {} });
    let resp = app(HttpConfig::new())
        .oneshot(post(
            call,
            &[
                ("mcp-session-id", "never-minted"),
                ("MCP-Protocol-Version", "2025-11-25"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let v = json_body(resp).await;
    assert_eq!(v["id"], 7);
    assert!(v["error"]["code"].is_i64());
}

/// A duplicate `Mcp-Session-Id` is rejected with `400` + `HEADER_MISMATCH`
/// unconditionally, while a single non-visible-ASCII `Mcp-Session-Id` is a
/// `400` Invalid Request.
#[tokio::test]
async fn a_session_header_that_names_no_session_is_an_invalid_request() {
    let app = app(HttpConfig::new());
    let sid = legacy_session(&app).await;
    let call = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {} });
    let version = ("MCP-Protocol-Version", "2025-11-25");
    for (headers, expected_code) in [
        (
            vec![
                ("mcp-session-id", sid.as_str()),
                ("mcp-session-id", sid.as_str()),
                version,
            ],
            codes::HEADER_MISMATCH,
        ),
        (
            vec![("mcp-session-id", "has space"), version],
            codes::INVALID_REQUEST,
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(post(call.clone(), &headers))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{headers:?}");
        let v = json_body(resp).await;
        assert_eq!(v["error"]["code"], expected_code, "{headers:?}: {v}");
    }
}

/// "The HTTP response body MAY comprise a JSON-RPC error response that has no
/// `id`": a refused Origin says why in a body a client can parse.
#[tokio::test]
async fn a_refused_origin_answers_a_json_rpc_body() {
    let mut req = post(modern_list(8), &MODERN);
    req.headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    let resp = app(HttpConfig::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let v = json_body(resp).await;
    assert!(v["error"]["code"].is_i64());
    assert!(v["id"].is_null());
}

/// A full session table refuses a newcomer with `503` + `Retry-After`, and
/// the session it already holds keeps working. It used to evict the least
/// recently used session instead, so an anonymous `initialize` flood pushed
/// out every real one.
#[tokio::test]
async fn a_full_session_table_refuses_initialize_and_keeps_its_sessions() {
    let dispatcher = VersionDispatcher::with_config(
        Plain,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new()
            .with_session_backend(Arc::new(turbomcp_server::SessionStore::with_capacity(1))),
    );
    let terminator = dispatcher.session_terminator();
    let app = service(
        dispatcher,
        HttpConfig::new().with_session_terminator(Arc::new(terminator)),
    );
    let sid = legacy_session(&app).await;

    let init = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "flood", "version": "1" },
        }
    });
    let refused = app.clone().oneshot(post(init, &[])).await.unwrap();
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(refused.headers().contains_key(header::RETRY_AFTER));
    assert!(refused.headers().get("mcp-session-id").is_none());

    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let resp = app
        .oneshot(post(list, &[("mcp-session-id", &sid)]))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

async fn error_of(
    resp: axum::http::Response<turbomcp_transport_http::HttpBody>,
) -> (StatusCode, Value) {
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("a JSON-RPC body");
    (status, body["error"].clone())
}

/// "The client MUST NOT send JSON-RPC responses" on `2026-07-28`.
#[tokio::test]
async fn a_response_posted_on_the_stateless_wire_is_refused() {
    let resp = app(HttpConfig::new())
        .oneshot(post(
            json!({ "jsonrpc": "2.0", "id": "srv-1", "result": {} }),
            &[("MCP-Protocol-Version", "2026-07-28")],
        ))
        .await
        .unwrap();
    let (status, error) = error_of(resp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], codes::INVALID_REQUEST);
}

/// A body naming a revision this server doesn't serve is answered as an
/// unsupported version, not as a request missing its session.
#[tokio::test]
async fn a_body_stating_an_unserved_version_is_an_unsupported_version() {
    let mut body = modern_list(1);
    body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2027-01-01");
    let resp = app(HttpConfig::new())
        .oneshot(post(body, &[]))
        .await
        .unwrap();
    let (status, error) = error_of(resp).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], codes::UNSUPPORTED_PROTOCOL_VERSION);
    assert_eq!(error["data"]["requested"], "2027-01-01");
}

/// A POST body is JSON: anything else is `415`, with a JSON-RPC body.
#[tokio::test]
async fn a_post_that_is_not_json_is_415() {
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("accept", "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(modern_list(1).to_string()))
        .unwrap();
    let (status, error) = error_of(app(HttpConfig::new()).oneshot(req).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(error["code"], codes::INVALID_REQUEST);
}

/// Over the body limit: still `413`, now with a JSON-RPC body a `2026-07-28`
/// client won't mistake for a legacy server's.
#[tokio::test]
async fn an_oversized_body_is_413_with_a_json_rpc_body() {
    let mut body = modern_list(1);
    body["params"]["pad"] = json!("x".repeat(4096));
    let resp = app(HttpConfig::new().with_max_body_bytes(1024))
        .oneshot(post(body, &MODERN))
        .await
        .unwrap();
    let (status, error) = error_of(resp).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error["code"], codes::INVALID_REQUEST);
}
