//! End-to-end RFC 9449 / SEP-1932 DPoP over Streamable HTTP:
//! - `OAuthSession` over `connect_http_transport` (`HttpDirectRequester` fast path)
//! - AS + RS `use_dpop_nonce` retry + proactive `2xx` nonce rotation
//! - Concurrent requests sharing RS nonce recovery without re-authorizing
//! - `403 DPoP error="insufficient_scope"` step-up authorization
//! - Durable `CredentialStore` restore with matching vs mismatched DPoP key
//! - Stateful `DELETE` carrying a fresh DPoP proof
//! - `MachineSession` with DPoP and RS `use_dpop_nonce`

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use turbomcp::CancellationToken;
use turbomcp::auth::NetworkPolicy;
use turbomcp::auth::client::{
    CallbackParams, ClientCredentials, CredentialStore, DpopKey, DynamicRegistration,
    MachineAuthorization, MemoryCredentialStore, OAuthClient, RegistrationStrategy, TokenSet,
};
use turbomcp::client::oauth::{AuthorizationHandler, MachineSession, OAuthSession};
use turbomcp::client::{
    BearerSource, ClientBuilder, ConnectMode, HttpClientTransport, async_trait,
};
use turbomcp::http::{HttpConfig, service as http_service};
use turbomcp::prelude::*;

#[derive(Clone)]
struct DpopDemo;

#[server(name = "dpop-demo", version = "1.0.0")]
impl DpopDemo {
    /// Echo a message.
    #[tool]
    async fn echo(&self, msg: String) -> String {
        format!("echo: {msg}")
    }
}

fn b64url_decode(input: &str) -> Vec<u8> {
    fn val(b: u8) -> u8 {
        match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            other => panic!("invalid base64url byte: {other}"),
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let a = u32::from(val(chunk[0]));
        let b = u32::from(val(chunk[1]));
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk.len() > 2 {
            let c = u32::from(val(chunk[2]));
            out.push((((b & 0xf) << 4) | (c >> 2)) as u8);
            if chunk.len() > 3 {
                let d = u32::from(val(chunk[3]));
                out.push((((c & 0x3) << 6) | d) as u8);
            }
        }
    }
    out
}

fn decode_jwt_parts(jwt: &str) -> (Value, Value) {
    let mut parts = jwt.split('.');
    let header: Value = serde_json::from_slice(&b64url_decode(parts.next().unwrap())).unwrap();
    let payload: Value = serde_json::from_slice(&b64url_decode(parts.next().unwrap())).unwrap();
    assert!(parts.next().is_some());
    (header, payload)
}

#[derive(Default)]
struct ServerState {
    base: String,
    as_nonce: String,
    rs_nonce: String,
    rotate_rs_nonce: Option<String>,
    require_scope: Option<String>,
    seen_jtis: HashSet<String>,
    replay_detected: bool,
    seen_methods: Vec<String>,
    seen_nonces: Vec<Option<String>>,
    issued_tokens: HashMap<String, Vec<String>>,
    next_token_id: u32,
    authorize_count: u32,
    step_up_triggered: bool,
}

async fn dpop_guard(
    State(st): State<Arc<Mutex<ServerState>>>,
    req: Request,
    next: Next,
) -> Response {
    let method = req.method().as_str().to_owned();
    let (base, rs_nonce, rotate_rs_nonce, require_scope) = {
        let s = st.lock().unwrap();
        (
            s.base.clone(),
            s.rs_nonce.clone(),
            s.rotate_rs_nonce.clone(),
            s.require_scope.clone(),
        )
    };
    let prm = format!("{base}/.well-known/oauth-protected-resource/mcp");
    let Some(auth) = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
    else {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                format!("DPoP resource_metadata=\"{prm}\""),
            )],
            Json(json!({"error": "unauthorized"})),
        )
            .into_response();
    };
    let Some(token) = auth.strip_prefix("DPoP ") else {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                format!("DPoP error=\"invalid_token\", resource_metadata=\"{prm}\""),
            )],
            Json(json!({"error": "expected DPoP scheme"})),
        )
            .into_response();
    };
    let Some(proof) = req.headers().get("dpop").and_then(|v| v.to_str().ok()) else {
        return (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                format!("DPoP error=\"invalid_dpop_proof\", resource_metadata=\"{prm}\""),
            )],
            Json(json!({"error": "missing DPoP proof"})),
        )
            .into_response();
    };
    let (hdr, claims) = decode_jwt_parts(proof);
    assert_eq!(hdr["typ"], "dpop+jwt");
    assert_eq!(hdr["alg"], "ES256");
    assert_eq!(claims["htm"], method);
    assert_eq!(claims["htu"], format!("{base}/mcp"));
    assert!(claims.get("ath").is_some());

    let jti = claims["jti"].as_str().unwrap().to_owned();
    let got_nonce = claims
        .get("nonce")
        .and_then(Value::as_str)
        .map(str::to_owned);
    {
        let mut s = st.lock().unwrap();
        if !s.seen_jtis.insert(jti) {
            s.replay_detected = true;
        }
        s.seen_methods.push(method);
        s.seen_nonces.push(got_nonce.clone());
    }
    if got_nonce.as_deref() != Some(rs_nonce.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            [
                (
                    "www-authenticate",
                    format!("DPoP error=\"use_dpop_nonce\", resource_metadata=\"{prm}\""),
                ),
                ("dpop-nonce", rs_nonce),
            ],
            Json(json!({"error": "use_dpop_nonce"})),
        )
            .into_response();
    }
    let scopes = {
        let s = st.lock().unwrap();
        s.issued_tokens.get(token).cloned().unwrap_or_default()
    };
    if let Some(req_scope) = require_scope
        && !scopes.contains(&req_scope)
    {
        st.lock().unwrap().step_up_triggered = true;
        return (
            StatusCode::FORBIDDEN,
            [(
                "www-authenticate",
                format!(
                    "DPoP error=\"insufficient_scope\", scope=\"{req_scope}\", resource_metadata=\"{prm}\""
                ),
            )],
            Json(json!({"error": "insufficient_scope"})),
        )
            .into_response();
    }
    let mut resp = next.run(req).await;
    if let Some(next_nonce) = rotate_rs_nonce {
        resp.headers_mut()
            .insert("dpop-nonce", next_nonce.parse().unwrap());
    }
    resp
}

async fn spawn_dpop_mcp_server(state: Arc<Mutex<ServerState>>) -> (String, CancellationToken) {
    let shutdown = CancellationToken::new();
    let mcp = http_service(DpopDemo.into_server().build(), HttpConfig::new());
    let mcp_router =
        Router::new()
            .route_service("/mcp", mcp)
            .layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                dpop_guard,
            ));
    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(|State(st): State<Arc<Mutex<ServerState>>>| async move {
                let base = st.lock().unwrap().base.clone();
                Json(json!({
                    "resource": format!("{base}/mcp"),
                    "authorization_servers": [base],
                    "scopes_supported": ["mcp:read"],
                }))
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(|State(st): State<Arc<Mutex<ServerState>>>| async move {
                let base = st.lock().unwrap().base.clone();
                Json(json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "registration_endpoint": format!("{base}/register"),
                    "code_challenge_methods_supported": ["S256"],
                    "grant_types_supported": [
                        "authorization_code",
                        "refresh_token",
                        "client_credentials",
                    ],
                    "dpop_signing_alg_values_supported": ["ES256"],
                }))
            }),
        )
        .route(
            "/register",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "client_id": "dpop-client",
                        "token_endpoint_auth_method": "none",
                    })),
                )
            }),
        )
        .route(
            "/authorize",
            get(
                |State(st): State<Arc<Mutex<ServerState>>>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let iss = {
                        let mut s = st.lock().unwrap();
                        s.authorize_count += 1;
                        s.base.clone()
                    };
                    let scope = q.get("scope").cloned().unwrap_or_default();
                    let redirect = q.get("redirect_uri").unwrap();
                    let csrf = q.get("state").unwrap();
                    Redirect::temporary(&format!(
                        "{redirect}?code=code-{scope}&state={csrf}&iss={iss}"
                    ))
                },
            ),
        )
        .route(
            "/token",
            post(
                |State(st): State<Arc<Mutex<ServerState>>>,
                 headers: HeaderMap,
                 Form(form): Form<HashMap<String, String>>| async move {
                    let proof = headers.get("dpop").unwrap().to_str().unwrap();
                    let (_, claims) = decode_jwt_parts(proof);
                    let expected_nonce = st.lock().unwrap().as_nonce.clone();
                    if claims.get("nonce").and_then(Value::as_str) != Some(expected_nonce.as_str())
                    {
                        return (
                            StatusCode::BAD_REQUEST,
                            [("dpop-nonce", expected_nonce)],
                            Json(json!({"error": "use_dpop_nonce"})),
                        )
                            .into_response();
                    }
                    let scope_str = form
                        .get("code")
                        .and_then(|c| c.strip_prefix("code-"))
                        .map(str::to_owned)
                        .or_else(|| form.get("scope").cloned())
                        .unwrap_or_default();
                    let scopes: Vec<String> =
                        scope_str.split_whitespace().map(str::to_owned).collect();
                    let token = {
                        let mut s = st.lock().unwrap();
                        s.next_token_id += 1;
                        let t = format!("dpop-tok-{}", s.next_token_id);
                        s.issued_tokens.insert(t.clone(), scopes.clone());
                        t
                    };
                    (
                        StatusCode::OK,
                        Json(json!({
                            "access_token": token,
                            "refresh_token": "rt-dpop",
                            "token_type": "DPoP",
                            "expires_in": 3600,
                            "scope": scopes.join(" "),
                        })),
                    )
                        .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&state))
        .merge(mcp_router);

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    state.lock().unwrap().base.clone_from(&base);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("{base}/mcp"), shutdown)
}

struct AutoConsent;

#[async_trait]
impl AuthorizationHandler for AutoConsent {
    async fn authorize(&self, url: &str) -> Result<CallbackParams, String> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = http.get(url).send().await.map_err(|e| e.to_string())?;
        let loc = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or("missing location")?;
        Ok(CallbackParams::from_query(loc))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_session_full_dpop_lifecycle_nonce_rotation_step_up_and_delete() {
    let state = Arc::new(Mutex::new(ServerState {
        as_nonce: "as-1".into(),
        rs_nonce: "rs-1".into(),
        rotate_rs_nonce: Some("rs-2".into()),
        ..Default::default()
    }));
    let (url, shutdown) = spawn_dpop_mcp_server(Arc::clone(&state)).await;
    let store = Arc::new(MemoryCredentialStore::default());
    let key = Arc::new(DpopKey::generate_es256().unwrap());

    let oauth = OAuthClient::new(
        &url,
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-session-test",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_store(store.clone())
    .with_dpop_signer(key.clone());

    let session = Arc::new(OAuthSession::new(oauth, Arc::new(AutoConsent)));
    let transport = HttpClientTransport::new(&url)
        .unwrap()
        .with_bearer_source(Arc::clone(&session) as Arc<dyn BearerSource>);
    let builder =
        ClientBuilder::new("dpop-client", "1.0.0").with_connect_mode(ConnectMode::Stateful);
    let client = turbomcp::client::connect_http_transport(builder, transport)
        .await
        .unwrap();

    // Advance RS required nonce to the proactively rotated `rs-2` before calling tools.
    state.lock().unwrap().rs_nonce = "rs-2".into();
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 1);

    // Concurrent calls when RS forces another nonce rotation succeed without re-authorizing.
    state.lock().unwrap().rs_nonce = "rs-3".into();
    state.lock().unwrap().rotate_rs_nonce = None;
    let (r1, r2) = tokio::join!(
        client
            .call_tool("echo")
            .arguments(json!({ "msg": "one" }).as_object().unwrap().clone()),
        client
            .call_tool("echo")
            .arguments(json!({ "msg": "two" }).as_object().unwrap().clone()),
    );
    assert!(r1.is_ok(), "{r1:?}");
    assert!(r2.is_ok(), "{r2:?}");
    assert_eq!(state.lock().unwrap().authorize_count, 1);

    // Trigger 403 DPoP error="insufficient_scope", scope="files:write".
    state.lock().unwrap().require_scope = Some("files:write".into());
    let r3 = client
        .call_tool("echo")
        .arguments(json!({ "msg": "step-up" }).as_object().unwrap().clone())
        .await;
    assert!(r3.is_ok(), "{r3:?}");
    {
        let st = state.lock().unwrap();
        assert!(st.step_up_triggered);
        assert_eq!(st.authorize_count, 2);
    }

    // Close sends authenticated DELETE with DPoP proof.
    client.close().await;
    {
        let st = state.lock().unwrap();
        assert!(!st.replay_detected, "duplicate DPoP jti observed");
        assert!(
            st.seen_methods.iter().any(|m| m == "DELETE"),
            "DELETE missing: {:?}",
            st.seen_methods
        );
    }

    // Durable restore succeeds with the matching DpopKey, and returns false with a different key.
    let same_key_oauth = OAuthClient::new(
        &url,
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-session-test",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_store(store.clone())
    .with_dpop_signer(key);
    assert!(
        OAuthSession::new(same_key_oauth, Arc::new(AutoConsent))
            .restore()
            .await
            .unwrap()
    );

    let different_key_oauth = OAuthClient::new(
        &url,
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-session-test",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_store(store)
    .with_dpop_signer(Arc::new(DpopKey::generate_es256().unwrap()));
    // Mismatched key refreshes with the new key when a refresh token is usable.
    let restored = OAuthSession::new(different_key_oauth, Arc::new(AutoConsent))
        .restore()
        .await
        .unwrap();
    assert!(
        restored,
        "refreshable DPoP token rotates cleanly to the new signer key"
    );

    // Mismatched key with no refresh token refuses to restore rather than
    // presenting a token bound to a different proof key.
    let issuer = url.strip_suffix("/mcp").unwrap();
    let unrefreshable_store = Arc::new(MemoryCredentialStore::default());
    let wrong_jkt_token: TokenSet = serde_json::from_value(json!({
        "access_token": "dpop-no-refresh",
        "expires_at_epoch_secs": 4_102_444_800u64,
        "scopes": ["mcp:read"],
        "dpop_jkt": "different-key-thumbprint",
    }))
    .unwrap();
    unrefreshable_store
        .store_tokens(issuer, &url, &wrong_jkt_token)
        .await
        .unwrap();
    let unrefreshable_oauth = OAuthClient::new(
        &url,
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-session-test",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_store(unrefreshable_store)
    .with_dpop_signer(Arc::new(DpopKey::generate_es256().unwrap()));
    assert!(
        !OAuthSession::new(unrefreshable_oauth, Arc::new(AutoConsent))
            .restore()
            .await
            .unwrap(),
        "unrefreshable DPoP token bound to another key must not restore"
    );

    shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_session_works_with_dpop_and_rs_nonce() {
    let state = Arc::new(Mutex::new(ServerState {
        as_nonce: "as-m".into(),
        rs_nonce: "rs-m".into(),
        ..Default::default()
    }));
    let (url, shutdown) = spawn_dpop_mcp_server(Arc::clone(&state)).await;
    let issuer = url.strip_suffix("/mcp").unwrap().to_owned();
    let engine = MachineAuthorization::new(
        &url,
        issuer,
        ClientCredentials::confidential("svc", "secret"),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let session = Arc::new(MachineSession::client_credentials(engine));
    let transport = HttpClientTransport::new(&url)
        .unwrap()
        .with_bearer_source(session as Arc<dyn BearerSource>);
    let builder = ClientBuilder::new("m2m", "1.0.0").with_connect_mode(ConnectMode::Stateless);
    let client = turbomcp::client::connect_http_transport(builder, transport)
        .await
        .unwrap();
    let res = client
        .call_tool("echo")
        .arguments(json!({ "msg": "m2m" }).as_object().unwrap().clone())
        .await;
    assert!(res.is_ok(), "{res:?}");
    assert!(!state.lock().unwrap().replay_detected);
    client.close().await;
    shutdown.cancel();
}
