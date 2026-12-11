//! Resource-server auth wired into the HTTP transport: the RFC 9728 metadata
//! endpoint, 401 on unauthenticated requests, and a valid bearer token both
//! passing AND reaching the handler as `ctx.base.identity`.

#![cfg(feature = "http-server")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use tower::ServiceExt;
use turbomcp_auth::{JwtValidator, ResourceMetadata, ResourceServer, StaticJwks};
use turbomcp_core::{Implementation, McpResult, SessionId};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_service::{SessionTerminator, TerminateFuture};
use turbomcp_transport_http::{HttpConfig, service};

const SECRET: &[u8] = b"test-hmac-secret-key-thirty-two!";
const KID: &str = "test-1";
const RESOURCE: &str = "https://mcp.example.com";
const ISSUER: &str = "https://auth.example.com";
const METADATA_URL: &str = "https://mcp.example.com/.well-known/oauth-protected-resource";

/// A tool that echoes the authenticated subject — proves identity reached the
/// handler through the dispatcher.
#[derive(Clone)]
struct Whoami;

impl McpServerCore for Whoami {
    fn server_info(&self) -> Implementation {
        Implementation::new("whoami", "0.1.0")
    }
}

impl WithTools for Whoami {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("whoami", serde_json::json!({"type":"object"})),
            neutral::Tool::new("write", serde_json::json!({"type":"object"})),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        // A per-tool scope check, written by hand: what `#[tool(scopes(…))]`
        // generates.
        if params.name == "write" {
            let needed = ["files:read", "files:write"];
            if !ctx.base.identity.has_scopes(&needed) {
                return Err(turbomcp_core::McpError::insufficient_scope(needed));
            }
            return Ok(neutral::CallToolResult::text("written"));
        }
        let who = ctx
            .base
            .identity
            .subject()
            .unwrap_or("anonymous")
            .to_owned();
        Ok(neutral::CallToolResult::text(who))
    }
}

fn app() -> turbomcp_transport_http::HttpService {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let metadata = ResourceMetadata::new(RESOURCE, [ISSUER]);
    let rs = ResourceServer::new(validator, metadata, METADATA_URL);
    let dispatcher = VersionDispatcher::new(Whoami, MethodRouter::new().with_tools());
    service(
        dispatcher,
        HttpConfig::new().with_authenticator(Arc::new(rs)),
    )
}

fn token() -> String {
    token_with_scope(None)
}

fn token_with_scope(scope: Option<&str>) -> String {
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.to_owned());
    let mut claims = json!({
        "sub": "alice", "aud": RESOURCE, "iss": ISSUER, "exp": 4_102_444_800i64,
    });
    if let Some(scope) = scope {
        claims["scope"] = json!(scope);
    }
    encode(
        &header,
        &claims,
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap()
}

fn call_request(auth: Option<&str>) -> Request<Body> {
    call_tool_request("whoami", auth)
}

fn call_tool_request(tool: &str, auth: Option<&str>) -> Request<Body> {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": tool, "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        }
    });
    let mut req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        // The draft envelope requires the mirrored request-metadata headers.
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", tool);
    if let Some(auth) = auth {
        req = req.header(header::AUTHORIZATION, auth);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

async fn body_json(resp: axum::http::Response<turbomcp_transport_http::HttpBody>) -> Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// The GET notification stream is part of the protected resource: without a
/// token it is 401 (never an open SSE pipe), with one it opens.
#[tokio::test]
async fn get_stream_requires_auth() {
    let get = |auth: Option<String>| {
        let mut req = Request::builder()
            .method("GET")
            .uri("/mcp")
            .header(header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", "s-1");
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        req.body(Body::empty()).unwrap()
    };

    let resp = app().oneshot(get(None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.contains(&format!("resource_metadata=\"{METADATA_URL}\"")));

    let resp = app()
        .oneshot(get(Some(format!("Bearer {}", token()))))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_IMPLEMENTED,
        "a custom authenticated router must supply session ownership before opening GET"
    );
}

/// Counts terminations; reports every session as having existed.
struct CountingTerminator(AtomicUsize);

impl SessionTerminator for CountingTerminator {
    fn owns<'a>(&'a self, _sid: &'a SessionId, _owner: Option<&'a str>) -> TerminateFuture<'a> {
        Box::pin(async { Ok(true) })
    }

    fn terminate<'a>(
        &'a self,
        _session_id: &'a SessionId,
        _owner: Option<&'a str>,
    ) -> TerminateFuture<'a> {
        self.0.fetch_add(1, SeqCst);
        Box::pin(async { Ok(true) })
    }
}

/// DELETE (session termination) is protected too: an unauthenticated DELETE is
/// 401 and must NOT reach the terminator; an authenticated one is 204 and does.
#[tokio::test]
async fn delete_requires_auth_before_terminating() {
    let terminator = Arc::new(CountingTerminator(AtomicUsize::new(0)));
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let rs = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, [ISSUER]),
        METADATA_URL,
    );
    let dispatcher = VersionDispatcher::new(Whoami, MethodRouter::new().with_tools());
    let app = service(
        dispatcher,
        HttpConfig::new()
            .with_authenticator(Arc::new(rs))
            .with_session_terminator(Arc::clone(&terminator) as Arc<dyn SessionTerminator>),
    );

    let delete = |auth: Option<String>| {
        let mut req = Request::builder()
            .method("DELETE")
            .uri("/mcp")
            .header("mcp-session-id", "s-1");
        if let Some(auth) = auth {
            req = req.header(header::AUTHORIZATION, auth);
        }
        req.body(Body::empty()).unwrap()
    };

    let resp = app.clone().oneshot(delete(None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        terminator.0.load(SeqCst),
        0,
        "an unauthenticated DELETE must not terminate the session"
    );

    let resp = app
        .oneshot(delete(Some(format!("Bearer {}", token()))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(terminator.0.load(SeqCst), 1);
}

/// A valid token lacking a required scope is 403 `insufficient_scope` on the
/// wire (RFC 6750 §3.1), with the challenge naming the needed scope.
#[tokio::test]
async fn insufficient_scope_is_403_over_the_wire() {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let rs = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, [ISSUER]).with_scopes_supported(["mcp:use"]),
        METADATA_URL,
    )
    .with_required_scopes(["mcp:use"]);
    let dispatcher = VersionDispatcher::new(Whoami, MethodRouter::new().with_tools());
    let app = service(
        dispatcher,
        HttpConfig::new().with_authenticator(Arc::new(rs)),
    );

    // token() carries no `scope` claim at all.
    let auth = format!("Bearer {}", token());
    let resp = app.oneshot(call_request(Some(&auth))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(
        challenge.contains("error=\"insufficient_scope\""),
        "{challenge}"
    );
    assert!(challenge.contains("scope=\"mcp:use\""), "{challenge}");
}

/// A tool that needs scopes the token lacks answers the spec's step-up
/// challenge ("Runtime Insufficient Scope Errors"), naming every scope the
/// tool needs, and the body says the same for a client that doesn't step up.
#[tokio::test]
async fn a_tool_needing_more_scope_answers_a_step_up_challenge() {
    let auth = format!("Bearer {}", token_with_scope(Some("files:read")));
    let resp = app()
        .oneshot(call_tool_request("write", Some(&auth)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        challenge.contains("error=\"insufficient_scope\""),
        "{challenge}"
    );
    assert!(
        challenge.contains("scope=\"files:read files:write\""),
        "{challenge}"
    );
    assert!(
        challenge.contains(&format!("resource_metadata=\"{METADATA_URL}\"")),
        "{challenge}"
    );
    let body = body_json(resp).await;
    assert_eq!(body["id"], 1);
    assert_eq!(body["error"]["code"], -32000);
    assert_eq!(
        body["error"]["data"]["requiredScopes"],
        json!(["files:read", "files:write"])
    );

    // With the scopes, the same call goes through.
    let auth = format!(
        "Bearer {}",
        token_with_scope(Some("files:read files:write"))
    );
    let resp = app()
        .oneshot(call_tool_request("write", Some(&auth)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["result"]["content"][0]["text"], "written");
}

#[tokio::test]
async fn metadata_endpoint_is_public() {
    let req = Request::builder()
        .method("GET")
        .uri("/.well-known/oauth-protected-resource")
        .body(Body::empty())
        .unwrap();
    let resp = app().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let doc = body_json(resp).await;
    assert_eq!(doc["resource"], RESOURCE);
    assert_eq!(doc["authorization_servers"][0], ISSUER);
}

#[tokio::test]
async fn unauthenticated_post_is_401_with_challenge() {
    let resp = app().oneshot(call_request(None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.starts_with("Bearer"));
    assert!(challenge.contains(&format!("resource_metadata=\"{METADATA_URL}\"")));
    // No token presented → no error= code.
    assert!(!challenge.contains("error="));
}

#[tokio::test]
async fn invalid_token_is_401_invalid_token() {
    let resp = app()
        .oneshot(call_request(Some("Bearer not-a-jwt")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.contains("error=\"invalid_token\""));
}

/// `Authorization` holds one credential. A request carrying two is
/// refused, valid or not, so a proxy in front that checked one copy and
/// this server can't each act on a different one.
#[tokio::test]
async fn a_repeated_authorization_header_is_400_invalid_request() {
    let valid = format!("Bearer {}", token());
    let mut req = call_request(Some(&valid));
    req.headers_mut().append(
        header::AUTHORIZATION,
        valid.parse().expect("a header value"),
    );
    let resp = app().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(
        challenge.contains("error=\"invalid_request\""),
        "{challenge}"
    );
    // A `400` with no body reads, to a client that speaks both eras, as a
    // legacy server's, and it falls back to `initialize` (2026-07-28
    // §Backward Compatibility): it carries the JSON-RPC error.
    let body = body_json(resp).await;
    assert_eq!(body["error"]["code"], -32600, "{body}");
    assert!(body["id"].is_null(), "{body}");
}

/// A malformed `Bearer` header is the same `400`, with the same body.
#[tokio::test]
async fn a_bearer_header_with_no_token_is_400_with_a_json_rpc_error() {
    let resp = app().oneshot(call_request(Some("Bearer "))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        resp.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains("error=\"invalid_request\"")
    );
    let body = body_json(resp).await;
    assert_eq!(body["error"]["code"], -32600, "{body}");
}

#[tokio::test]
async fn valid_token_authorizes_and_reaches_handler_identity() {
    let auth = format!("Bearer {}", token());
    let resp = app().oneshot(call_request(Some(&auth))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let result = body_json(resp).await;
    // The handler echoed ctx.base.identity.subject().
    assert_eq!(result["result"]["content"][0]["text"], "alice");
}

#[tokio::test]
async fn forged_identity_meta_is_stripped_before_auth() {
    // A client tries to assert identity directly via internal _meta. The
    // boundary sanitizes it, and (no token) the request is 401 — the forged
    // subject never reaches the handler.
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "whoami", "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.turbomcp.internal/identity": { "sub": "admin", "claims": {} },
            }
        }
    });
    let req = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// RFC 9728 §3.1 puts a resource's metadata at the well-known segment
/// followed by the resource's path, and MCP clients look there first. Only
/// the root was served, so an authenticator configured with the correct
/// path-inserted URL sent clients to a 404.
#[tokio::test]
async fn metadata_is_served_at_the_path_inserted_location_too() {
    for uri in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let resp = app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        assert_eq!(body_json(resp).await["resource"], RESOURCE, "{uri}");
    }
}

/// Mounted in an app of your own at a path under a prefix, the endpoint
/// still serves its metadata where RFC 9728 clients look: given its full
/// path and mounted at the root (what `HttpService` documents), not nested
/// under the prefix, which moved the well-known routes under it too.
#[tokio::test]
async fn an_endpoint_mounted_at_a_prefixed_path_serves_discovery_at_the_root() {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let metadata = ResourceMetadata::new(RESOURCE, [ISSUER]);
    let rs = ResourceServer::new(validator, metadata, METADATA_URL);
    let mcp = service(
        VersionDispatcher::new(Whoami, MethodRouter::new().with_tools()),
        HttpConfig::new()
            .with_path("/api/mcp")
            .with_authenticator(Arc::new(rs)),
    );
    let app = axum::Router::new()
        .route("/", axum::routing::get(|| async { "home" }))
        .fallback_service(mcp);
    for (uri, status) in [
        ("/", StatusCode::OK),
        (
            "/.well-known/oauth-protected-resource/api/mcp",
            StatusCode::OK,
        ),
        ("/api/mcp", StatusCode::UNAUTHORIZED),
    ] {
        let method = if uri == "/api/mcp" { "POST" } else { "GET" };
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("accept", "application/json, text/event-stream")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), status, "{uri}");
    }
}

/// A session's `GET` stream ends when the token that opened it expires, as a
/// WebSocket connection does: it used to carry notifications (which name
/// resource URIs) to a caller whose token had lapsed, until it closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_get_stream_ends_when_its_token_expires() {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let rs = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, [ISSUER]),
        METADATA_URL,
    );
    let dispatcher = VersionDispatcher::new(Whoami, MethodRouter::new().with_tools());
    let terminator = dispatcher.session_terminator();
    let app = service(
        dispatcher,
        HttpConfig::new()
            .with_authenticator(Arc::new(rs))
            .with_session_terminator(Arc::new(terminator)),
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.to_owned());
    let short = encode(
        &header,
        &json!({ "sub": "alice", "aud": RESOURCE, "iss": ISSUER, "exp": now + 2 }),
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap();
    let bearer = format!("Bearer {short}");

    let init = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("accept", "application/json, text/event-stream")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, &bearer)
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0", "id": 0, "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "clientInfo": { "name": "t", "version": "1" },
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    let sid = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();

    let stream = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/mcp")
                .header("accept", "text/event-stream")
                .header("mcp-session-id", &sid)
                .header("MCP-Protocol-Version", "2025-11-25")
                .header(header::AUTHORIZATION, &bearer)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let ended = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        stream.into_body().collect(),
    )
    .await;
    assert!(ended.is_ok(), "the stream outlived its token");
}

/// A token past its `exp` that the validator still takes, inside its
/// clock-skew allowance (60 s by default), serves a request as usual, but a
/// stream it opens would end the moment it began: its deadline has passed.
/// The client reconnected with the same token until the allowance ran out.
/// Opening a stream is refused instead with `401 invalid_token`, the
/// challenge naming the resource metadata, so the client gets a new token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_is_not_opened_on_a_token_already_past_its_exp() {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let rs = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, [ISSUER]),
        METADATA_URL,
    );
    let dispatcher = VersionDispatcher::new(Whoami, MethodRouter::new().with_tools());
    let terminator = dispatcher.session_terminator();
    let app = service(
        dispatcher,
        HttpConfig::new()
            .with_authenticator(Arc::new(rs))
            .with_session_terminator(Arc::new(terminator)),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.to_owned());
    let lapsed = encode(
        &header,
        &json!({ "sub": "alice", "aud": RESOURCE, "iss": ISSUER, "exp": now - 20 }),
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap();
    let bearer = format!("Bearer {lapsed}");

    // An ordinary request is served: the validator's allowance covers it.
    let init = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("accept", "application/json, text/event-stream")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, &bearer)
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0", "id": 0, "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "clientInfo": { "name": "t", "version": "1" },
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    let sid = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();

    let get = Request::builder()
        .method("GET")
        .uri("/mcp")
        .header("accept", "text/event-stream")
        .header("mcp-session-id", &sid)
        .header("MCP-Protocol-Version", "2025-11-25")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::empty())
        .unwrap();
    let listen = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "subscriptions/listen")
        .header(header::AUTHORIZATION, &bearer)
        .body(Body::from(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                    },
                    "notifications": {},
                }
            })
            .to_string(),
        ))
        .unwrap();
    for (what, request) in [("GET", get), ("listen", listen)] {
        let refused = app.clone().oneshot(request).await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{what}");
        let challenge = refused.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(
            challenge.contains("error=\"invalid_token\""),
            "{what}: {challenge}"
        );
        assert!(challenge.contains(METADATA_URL), "{what}: {challenge}");
    }
}

/// A `subscriptions/listen` stream ends when the token that opened it
/// expires, and the server ends it the way the spec has a server end a
/// subscription on its own initiative: it "SHOULD respond to the original
/// `subscriptions/listen` request with a completion result before closing
/// the stream". It used to stop with nothing, which a client reads as the
/// connection dropping.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listen_stream_ends_at_token_expiry_with_its_completion_result() {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let rs = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, [ISSUER]),
        METADATA_URL,
    );
    let app = service(
        VersionDispatcher::new(Whoami, MethodRouter::new().with_tools()),
        HttpConfig::new().with_authenticator(Arc::new(rs)),
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.to_owned());
    let short = encode(
        &header,
        &json!({ "sub": "alice", "aud": RESOURCE, "iss": ISSUER, "exp": now + 2 }),
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap();
    let listen = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "subscriptions/listen")
        .header(header::AUTHORIZATION, format!("Bearer {short}"))
        .body(Body::from(
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "subscriptions/listen",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                    },
                    "notifications": { "toolsListChanged": true },
                }
            })
            .to_string(),
        ))
        .unwrap();
    let stream = app.oneshot(listen).await.unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        stream.into_body().collect(),
    )
    .await
    .expect("the stream outlived its token")
    .unwrap()
    .to_bytes();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let last = text
        .split("\n\n")
        .filter_map(|event| event.lines().find_map(|l| l.strip_prefix("data:")))
        .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
        .last()
        .unwrap_or_else(|| panic!("no events: {text:?}"));
    assert_eq!(last["id"], 7, "the last event answers the listen: {text:?}");
    assert_eq!(last["result"]["resultType"], "complete", "{text:?}");
    assert_eq!(
        last["result"]["_meta"]["io.modelcontextprotocol/subscriptionId"], 7,
        "{text:?}"
    );
}
