//! The OAuth 2.1 client flow end-to-end against a mock authorization server:
//! discovery (well-known fallbacks + validation), dynamic registration with
//! `application_type`, PKCE (verified server-side), the RFC 8707 `resource`
//! parameter on both requests, RFC 9207 `iss` validation, token exchange,
//! refresh, and the issuer-keyed store. The "browser" is a redirect-following
//! HTTP GET.

#![cfg(feature = "oauth-client")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Form, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::Digest as _;

use turbomcp_auth::client::{
    CallbackParams, DynamicRegistration, LoopbackListener, OAuthClient, RegistrationStrategy,
    parse_bearer_challenge,
};

/// What the mock AS observed + its per-test behavior switches.
#[derive(Default)]
struct MockState {
    registrations: Vec<Value>,
    authorize_queries: Vec<HashMap<String, String>>,
    token_forms: Vec<HashMap<String, String>>,
    /// code → (pkce challenge, granted scope)
    codes: HashMap<String, String>,
    /// Override the `iss` sent on the redirect (mix-up attack simulation).
    iss_override: Option<String>,
    /// Omit `code_challenge_methods_supported` from AS metadata.
    omit_pkce: bool,
    /// Lie about the issuer in the AS metadata document (impersonation).
    issuer_override: Option<String>,
    /// Redirect without `iss`, though the metadata advertises it (RFC 9207).
    omit_iss: bool,
    /// Redirect with `error`/`error_description` instead of a code (the user
    /// refused consent, or the AS rejected the request).
    deny: Option<(String, Option<String>)>,
    /// Answer a refresh with no new `refresh_token` (an AS that doesn't
    /// rotate).
    no_refresh_rotation: bool,
    /// Refreshes answered so far; the live refresh token is the last one
    /// issued (`refresh-1` before any), and any other is refused, as a
    /// rotating server refuses a replayed one.
    refreshes: u32,
    /// `expires_in` for a refreshed access token (default an hour).
    refresh_expires_in: Option<u64>,
    /// Advertise a token endpoint somewhere else entirely — the document is
    /// what says where credentials go, and an honest-looking issuer can still
    /// name a plaintext one.
    token_endpoint_override: Option<String>,
    /// Point the resource's `authorization_servers` at another host.
    authorization_servers_override: Option<Vec<String>>,
    /// The `token_type` the code exchange answers with: `None` leaves it out.
    /// Defaults to `bearer` (see [`spawn_mock`]).
    token_type: Option<Option<String>>,
    /// Register clients as confidential, authenticating with this method
    /// (and refuse any other at the token endpoint), though the metadata
    /// lists both secret methods.
    registered_auth_method: Option<String>,
}

/// The secret a client registered with `registered_auth_method` gets.
const REGISTERED_SECRET: &str = "registered-secret";

type Shared = Arc<Mutex<MockState>>;

async fn spawn_mock(state: Shared) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route("/.well-known/oauth-authorization-server", get(as_metadata))
        .route("/register", post(register))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .with_state((state, base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

async fn resource_metadata(State((state, base)): State<(Shared, String)>) -> impl IntoResponse {
    let servers = state
        .lock()
        .unwrap()
        .authorization_servers_override
        .clone()
        .unwrap_or_else(|| vec![base.clone()]);
    axum::Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": servers,
        "scopes_supported": ["mcp:tools"],
    }))
}

async fn as_metadata(State((state, base)): State<(Shared, String)>) -> impl IntoResponse {
    let s = state.lock().unwrap();
    let mut meta = json!({
        "issuer": s.issuer_override.clone().unwrap_or_else(|| base.clone()),
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": s
            .token_endpoint_override
            .clone()
            .unwrap_or_else(|| format!("{base}/token")),
        "registration_endpoint": format!("{base}/register"),
        "authorization_response_iss_parameter_supported": true,
        "scopes_supported": ["mcp:tools", "files:write"],
    });
    if !s.omit_pkce {
        meta["code_challenge_methods_supported"] = json!(["S256"]);
    }
    if let Some(method) = s.registered_auth_method.as_deref() {
        meta["token_endpoint_auth_methods_supported"] = if method == "private_key_jwt" {
            json!(["private_key_jwt"])
        } else {
            json!(["client_secret_basic", "client_secret_post"])
        };
    }
    axum::Json(meta)
}

async fn register(
    State((state, _)): State<(Shared, String)>,
    axum::Json(body): axum::Json<Value>,
) -> impl IntoResponse {
    let mut s = state.lock().unwrap();
    s.registrations.push(body);
    // RFC 7591 §3.2.1: the answer carries the metadata actually registered,
    // which may differ from what the client asked for.
    match s.registered_auth_method.as_deref() {
        Some("private_key_jwt") => axum::Json(json!({
            "client_id": "dyn-client-1",
            "token_endpoint_auth_method": "private_key_jwt",
        })),
        Some(method) => axum::Json(json!({
            "client_id": "dyn-client-1",
            "client_secret": REGISTERED_SECRET,
            "token_endpoint_auth_method": method,
        })),
        None => axum::Json(json!({ "client_id": "dyn-client-1" })),
    }
}

async fn authorize(
    State((state, base)): State<(Shared, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let mut s = state.lock().unwrap();
    let challenge = params.get("code_challenge").cloned().unwrap_or_default();
    let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_default();
    let req_state = params.get("state").cloned().unwrap_or_default();
    let code = format!("code-{}", s.codes.len() + 1);
    s.codes.insert(code.clone(), challenge);
    let iss = s.iss_override.clone().unwrap_or(base);
    let iss_param = if s.omit_iss {
        String::new()
    } else {
        format!("&iss={}", urlencode(&iss))
    };
    let deny = s.deny.clone();
    s.authorize_queries.push(params);
    if let Some((error, description)) = deny {
        // The AS refused: no code, an `error`, optionally a description.
        let described = description
            .map(|d| format!("&error_description={}", urlencode(&d)))
            .unwrap_or_default();
        return Redirect::to(&format!(
            "{redirect_uri}?error={}{described}&state={req_state}{iss_param}",
            urlencode(&error)
        ));
    }
    // The user "consents" instantly: redirect with code + state + iss.
    Redirect::to(&format!(
        "{redirect_uri}?code={code}&state={req_state}{iss_param}"
    ))
}

async fn token(
    State((state, _)): State<(Shared, String)>,
    headers: axum::http::HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let mut s = state.lock().unwrap();
    s.token_forms.push(form.clone());
    // A server that enforces the method it registered the client with.
    let basic = headers.contains_key(axum::http::header::AUTHORIZATION);
    let post = form.get("client_secret").map(String::as_str) == Some(REGISTERED_SECRET);
    let authenticated = match s.registered_auth_method.as_deref() {
        Some("client_secret_post") => post && !basic,
        Some("client_secret_basic") => basic && !post,
        Some("private_key_jwt") => {
            !basic
                && !post
                && form.get("client_assertion_type").map(String::as_str)
                    == Some("urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
                && form.contains_key("client_assertion")
        }
        _ => true,
    };
    if !authenticated {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "invalid_client"})),
        )
            .into_response();
    }
    let grant = form.get("grant_type").map(String::as_str);
    if grant == Some("refresh_token") {
        let live = if s.no_refresh_rotation {
            1
        } else {
            s.refreshes + 1
        };
        if form.get("refresh_token").map(String::as_str) != Some(&format!("refresh-{live}")) {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        s.refreshes += 1;
        let next = s.refreshes + 1;
        let mut body = json!({
            "access_token": format!("access-{next}"),
            "token_type": "bearer",
            "expires_in": s.refresh_expires_in.unwrap_or(3600),
        });
        if !s.no_refresh_rotation {
            body["refresh_token"] = json!(format!("refresh-{next}"));
        }
        return axum::Json(body).into_response();
    }
    // authorization_code: verify PKCE — S256(verifier) must equal the
    // challenge recorded at /authorize.
    let code = form.get("code").cloned().unwrap_or_default();
    let Some(challenge) = s.codes.remove(&code) else {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    };
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
    let hashed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    if hashed != challenge {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": "invalid_grant", "error_description": "pkce"})),
        )
            .into_response();
    }
    let mut body = json!({
        "access_token": "access-1",
        "token_type": "bearer",
        "expires_in": 3600,
        "refresh_token": "refresh-1",
        "scope": "mcp:tools",
    });
    match s.token_type.clone() {
        Some(Some(token_type)) => body["token_type"] = json!(token_type),
        Some(None) => {
            body.as_object_mut().unwrap().remove("token_type");
        }
        None => {}
    }
    axum::Json(body).into_response()
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Drive the "browser": GET the authorization URL without following the
/// redirect, and hand back the callback parameters from `Location`.
async fn browser(authorize_url: &str) -> CallbackParams {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = http.get(authorize_url).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 303, "mock consent redirects");
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .expect("Location header");
    CallbackParams::from_query(location)
}

fn engine(base: &str) -> OAuthClient {
    engine_redirecting_to(base, "http://127.0.0.1:19999/callback")
}

fn engine_redirecting_to(base: &str, redirect_uri: &str) -> OAuthClient {
    OAuthClient::new(
        format!("{base}/mcp"),
        redirect_uri,
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "turbomcp-test",
            vec![redirect_uri.to_owned()],
        )),
    )
    .with_network_policy(turbomcp_auth::NetworkPolicy::default())
    .expect("the mock authorization server is on loopback")
}

/// The listener's `host:port`, from its redirect URI.
fn authority(redirect_uri: &str) -> String {
    let rest = redirect_uri.strip_prefix("http://").unwrap();
    rest[..rest.find('/').unwrap()].to_owned()
}

/// Whatever reaches the loopback listener first (an idle preconnect, a
/// favicon fetch, a forged callback without the authorization's `state`, the
/// right `state` with the wrong method) is answered and waited out. The
/// browser's real redirect ends the wait, its parameters complete the
/// authorization, and the port closes behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_loopback_listener_waits_for_its_own_redirect() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let listener = LoopbackListener::bind().await.unwrap();
    let redirect_uri = listener.redirect_uri();
    let authority = authority(&redirect_uri);
    let engine = engine_redirecting_to(&base, &redirect_uri);
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();

    let browser = async {
        // Opened first and never used: served beside the rest, not before.
        let _idle = tokio::net::TcpStream::connect(&authority).await.unwrap();
        let http = reqwest::Client::new();
        let status = |request: reqwest::RequestBuilder| async move {
            request.send().await.unwrap().status().as_u16()
        };
        let favicon = format!("http://{authority}/favicon.ico");
        assert_eq!(status(http.get(favicon)).await, 404);
        assert_eq!(status(http.get(&redirect_uri)).await, 400);
        let forged = format!("{redirect_uri}?code=forged&state=forged");
        assert_eq!(status(http.get(forged)).await, 400);
        let posted = format!("{redirect_uri}?code=x&state={}", urlencode(&pending.state));
        assert_eq!(status(http.post(posted)).await, 405);
        // The authorization server redirects the browser to the listener.
        let page = http.get(&pending.authorize_url).send().await.unwrap();
        assert_eq!(page.status().as_u16(), 200);
        let cache = page.headers().get("cache-control").cloned();
        assert_eq!(
            cache.as_ref().and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let text = page.text().await.unwrap();
        assert!(text.contains("Sign-in is complete"), "{text}");
    };
    let (callback, ()) = tokio::join!(
        listener.wait_for_callback(&pending, Duration::from_secs(30)),
        browser
    );
    let callback = callback.unwrap();
    assert_eq!(callback.code.as_deref(), Some("code-1"));
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();
    assert_eq!(tokens.access_token.as_str(), "access-1");
    assert!(tokio::net::TcpStream::connect(&authority).await.is_err());
}

/// A redirect with the authorization's `state` and the server's `error`
/// ends the wait too. Its page says sign-in didn't complete without
/// repeating the error, and `complete` reports it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_redirect_ends_the_wait_and_its_page_says_so() {
    let state = Shared::default();
    state.lock().unwrap().deny = Some((
        "access_denied".into(),
        Some("the user declined consent".into()),
    ));
    let base = spawn_mock(Arc::clone(&state)).await;
    let listener = LoopbackListener::bind().await.unwrap();
    let engine = engine_redirecting_to(&base, &listener.redirect_uri());
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();

    let browser = async {
        let page = reqwest::get(&pending.authorize_url).await.unwrap();
        assert_eq!(page.status().as_u16(), 200);
        let text = page.text().await.unwrap();
        assert!(text.contains("didn't complete"), "{text}");
        assert!(!text.contains("declined"), "{text}");
    };
    let (callback, ()) = tokio::join!(
        listener.wait_for_callback(&pending, Duration::from_secs(30)),
        browser
    );
    let callback = callback.unwrap();
    assert_eq!(callback.error.as_deref(), Some("access_denied"));
    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("access_denied"), "{err}");
}

/// With no redirect, the wait ends at its timeout, and a callback path that
/// isn't a path is refused at bind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wait_for_a_redirect_times_out() {
    let base = spawn_mock(Shared::default()).await;
    let listener = LoopbackListener::bind_path("/cb").await.unwrap();
    assert!(listener.redirect_uri().starts_with("http://127.0.0.1:"));
    assert!(listener.redirect_uri().ends_with("/cb"));
    let engine = engine_redirecting_to(&base, &listener.redirect_uri());
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let err = listener
        .wait_for_callback(&pending, Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(LoopbackListener::bind_path("cb").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_flow_discovery_registration_pkce_exchange_refresh() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    // Discovery from a parsed 401 challenge (the header names the metadata).
    let challenge = parse_bearer_challenge(&format!(
        "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\""
    ))
    .unwrap();
    let discovered = engine.discover(Some(&challenge)).await.unwrap();
    assert_eq!(discovered.server.issuer, base);

    // Registration: DCR fallback, with the mandatory application_type.
    let credentials = engine.credentials(&discovered).await.unwrap();
    assert_eq!(credentials.client_id, "dyn-client-1");
    {
        let s = state.lock().unwrap();
        assert_eq!(s.registrations.len(), 1);
        assert_eq!(s.registrations[0]["application_type"], "native");
        assert_eq!(s.registrations[0]["token_endpoint_auth_method"], "none");
    }

    // Scope selection: no challenge scope → resource scopes_supported.
    let scopes = OAuthClient::select_scopes(Some(&challenge), &discovered);
    assert_eq!(scopes, vec!["mcp:tools"]);

    // Authorize (PKCE + resource), "browser" consents, complete exchanges.
    let pending = engine.begin(&discovered, &credentials, &scopes).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();
    assert_eq!(tokens.access_token.as_str(), "access-1");
    assert_eq!(
        tokens.refresh_token.as_deref().map(String::as_str),
        Some("refresh-1")
    );
    assert_eq!(tokens.scopes, vec!["mcp:tools"]);

    // The RFC 8707 resource parameter reached BOTH requests.
    {
        let s = state.lock().unwrap();
        assert_eq!(
            s.authorize_queries[0].get("resource").map(String::as_str),
            Some(format!("{base}/mcp").as_str())
        );
        assert_eq!(
            s.token_forms[0].get("resource").map(String::as_str),
            Some(format!("{base}/mcp").as_str())
        );
        // And PKCE was real: challenge at authorize, verifier at token.
        assert!(s.authorize_queries[0].contains_key("code_challenge"));
        assert_eq!(
            s.authorize_queries[0]
                .get("code_challenge_method")
                .map(String::as_str),
            Some("S256")
        );
        assert!(s.token_forms[0].contains_key("code_verifier"));
    }

    // Refresh rotates and persists; resource parameter included again.
    let rotated = engine
        .refresh(&discovered, &credentials, &tokens)
        .await
        .unwrap();
    assert_eq!(rotated.access_token.as_str(), "access-2");
    assert_eq!(
        rotated.refresh_token.as_deref().map(String::as_str),
        Some("refresh-2")
    );
    {
        let s = state.lock().unwrap();
        let refresh_form = s.token_forms.last().unwrap();
        assert_eq!(
            refresh_form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert!(refresh_form.contains_key("resource"));
    }

    // The store is issuer-keyed: same issuer reuses the registration (no
    // second /register call) and remembers the rotated tokens.
    let again = engine.credentials(&discovered).await.unwrap();
    assert_eq!(again.client_id, "dyn-client-1");
    assert_eq!(state.lock().unwrap().registrations.len(), 1);
    assert_eq!(
        engine
            .stored_tokens(&discovered)
            .await
            .unwrap()
            .unwrap()
            .access_token
            .as_str(),
        "access-2"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn iss_mismatch_rejects_before_token_exchange() {
    let state = Shared::default();
    state.lock().unwrap().iss_override = Some("https://attacker.example".into());
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            turbomcp_auth::client::OAuthClientError::IssuerMismatch { .. }
        ),
        "got {err}"
    );
    // The code never reached the token endpoint (RFC 9207 MUST).
    assert!(state.lock().unwrap().token_forms.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_mismatch_discards_the_response() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let mut callback = browser(&pending.authorize_url).await;
    callback.state = Some("tampered".into());
    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("state mismatch"), "got {err}");
    assert!(state.lock().unwrap().token_forms.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_pkce_support_refuses_to_proceed() {
    let state = Shared::default();
    state.lock().unwrap().omit_pkce = true;
    let base = spawn_mock(Arc::clone(&state)).await;
    let err = engine(&base).discover(None).await.unwrap_err();
    assert!(
        matches!(
            err,
            turbomcp_auth::client::OAuthClientError::PkceUnsupported
        ),
        "got {err}"
    );
}

/// An issuer that checks out can still name a plaintext token endpoint, and
/// the token endpoint is where the client secret and the code actually go. The
/// endpoints are validated individually rather than inferred from the issuer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plaintext_token_endpoint_is_refused_even_from_an_honest_issuer() {
    let state = Shared::default();
    state.lock().unwrap().token_endpoint_override = Some("http://evil.example/token".into());
    let base = spawn_mock(Arc::clone(&state)).await;
    let err = engine(&base).discover(None).await.unwrap_err();
    assert!(
        matches!(
            &err,
            turbomcp_auth::client::OAuthClientError::InsecureUrl { what, .. }
                if what.contains("token endpoint")
        ),
        "got {err}"
    );
}

/// The resource's own metadata says where the user will be sent to authorize.
/// A plaintext entry is refused before the caller ever holds the document.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plaintext_advertised_authorization_server_is_refused() {
    let state = Shared::default();
    state.lock().unwrap().authorization_servers_override = Some(vec!["http://evil.example".into()]);
    let base = spawn_mock(Arc::clone(&state)).await;
    let err = engine(&base).discover(None).await.unwrap_err();
    assert!(
        matches!(
            &err,
            turbomcp_auth::client::OAuthClientError::InsecureUrl { what, .. }
                if what.contains("authorization server")
        ),
        "got {err}"
    );
}

/// The redirect URI is the caller's own, so discovery never sees it — and it is
/// where the authorization code lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_plaintext_redirect_uri_is_refused() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = OAuthClient::new(
        format!("{base}/mcp"),
        "http://evil.example/callback",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "turbomcp-test",
            vec!["http://evil.example/callback".to_owned()],
        )),
    )
    .with_network_policy(turbomcp_auth::NetworkPolicy::default())
    .expect("the mock authorization server is on loopback");
    let discovered = engine
        .discover(None)
        .await
        .expect("discovery itself is fine; the redirect URI is the caller's");
    let err = engine.credentials(&discovered).await.unwrap_err();
    assert!(
        matches!(
            &err,
            turbomcp_auth::client::OAuthClientError::InsecureUrl { what, .. }
                if what.contains("redirect URI")
        ),
        "got {err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_issuer_impersonation_is_rejected() {
    let state = Shared::default();
    state.lock().unwrap().issuer_override = Some("https://honest.example".into());
    let base = spawn_mock(Arc::clone(&state)).await;
    let err = engine(&base).discover(None).await.unwrap_err();
    assert!(err.to_string().contains("issuer mismatch"), "got {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preregistered_credentials_bound_to_a_different_issuer_error_out() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = OAuthClient::new(
        format!("{base}/mcp"),
        "http://127.0.0.1:19999/callback",
        RegistrationStrategy::preregistered(
            turbomcp_auth::client::ClientCredentials::public("pre-1"),
            "https://old-as.example",
        ),
    )
    .with_network_policy(turbomcp_auth::NetworkPolicy::default())
    .expect("the mock authorization server is on loopback");
    let discovered = engine.discover(None).await.unwrap();
    let err = engine.credentials(&discovered).await.unwrap_err();
    assert!(
        matches!(
            err,
            turbomcp_auth::client::OAuthClientError::IssuerChanged { .. }
        ),
        "got {err}"
    );
}

/// RFC 9207's other half: an AS that *advertises*
/// `authorization_response_iss_parameter_supported` and then answers without
/// `iss` must be refused. Accepting it would let an attacker strip the one
/// parameter that identifies which authorization server actually answered —
/// the mix-up defence is only worth anything if a missing `iss` fails closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_advertised_iss_that_goes_missing_is_refused() {
    let state = Shared::default();
    state.lock().unwrap().omit_iss = true;
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    assert!(callback.iss.is_none(), "the mock omitted it");

    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("omitted"),
        "the message should say what is missing: {err}"
    );
    // Nothing was redeemed (the check runs before the token endpoint).
    assert!(state.lock().unwrap().token_forms.is_empty());
}

/// The user refusing consent is an ordinary outcome, not a malformed one: the
/// `error` and its description must reach the caller so it can tell "you
/// declined" from "something broke".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_authorization_surfaces_its_error_and_description() {
    let state = Shared::default();
    state.lock().unwrap().deny = Some((
        "access_denied".into(),
        Some("the user declined consent".into()),
    ));
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;

    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("access_denied"), "{msg}");
    assert!(msg.contains("the user declined consent"), "{msg}");
    assert!(state.lock().unwrap().token_forms.is_empty());
}

/// A redirect that passes every check and still carries no `code` — an AS bug,
/// or a truncated URL pasted by hand. It must be a named error rather than an
/// exchange attempt with an empty code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_callback_with_neither_code_nor_error_is_rejected() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = CallbackParams::from_query(&format!(
        "?state={}&iss={}",
        urlencode(&pending.state),
        urlencode(&base)
    ));

    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no code"), "got {err}");
    assert!(state.lock().unwrap().token_forms.is_empty());

    // An empty `code=` is treated the same as a missing one.
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let empty_code = CallbackParams::from_query(&format!(
        "?code=&state={}&iss={}",
        urlencode(&pending.state),
        urlencode(&base)
    ));
    let err = engine
        .complete(&discovered, &credentials, pending, &empty_code)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no code"), "got {err}");
    assert!(state.lock().unwrap().token_forms.is_empty());
}

/// Refresh-token rotation is a SHOULD, not a MUST. An authorization server
/// that answers a refresh without a new one has kept the old one live — and
/// dropping it here would make the *next* refresh fail and force the user back
/// through interactive consent for no reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_rotating_refresh_keeps_the_existing_token() {
    let state = Shared::default();
    state.lock().unwrap().no_refresh_rotation = true;
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();

    let rotated = engine
        .refresh(&discovered, &credentials, &tokens)
        .await
        .unwrap();
    assert_eq!(rotated.access_token.as_str(), "access-2");
    assert_eq!(
        rotated.refresh_token.as_deref().map(String::as_str),
        Some("refresh-1"),
        "the previous refresh token must survive a non-rotating response"
    );
    // And it is what gets persisted, so a later refresh still works.
    assert_eq!(
        engine
            .stored_tokens(&discovered)
            .await
            .unwrap()
            .unwrap()
            .refresh_token
            .as_deref()
            .map(String::as_str),
        Some("refresh-1")
    );
}

/// Two sessions share one credential store. One refreshes, and the server
/// rotates the refresh token; the set it stores is then near expiry when the
/// other session, still holding the original, refreshes too. Redeeming the
/// original replays a refresh token the server has rotated away, which it
/// refuses (and may answer by revoking the whole token family), and the
/// refusal then deleted the good stored set. The stored refresh token is the
/// one to redeem.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_after_another_session_rotated_the_token_redeems_the_stored_one() {
    let state = Shared::default();
    state.lock().unwrap().refresh_expires_in = Some(5);
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let original = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();

    let first = engine
        .refresh(&discovered, &credentials, &original)
        .await
        .unwrap();
    assert_eq!(first.access_token.as_str(), "access-2");

    let second = engine
        .refresh(&discovered, &credentials, &original)
        .await
        .expect("redeemed the rotated refresh token");
    assert_eq!(second.access_token.as_str(), "access-3");
    let redeemed = state.lock().unwrap().token_forms.last().unwrap()["refresh_token"].clone();
    assert_eq!(
        redeemed, "refresh-2",
        "the stored refresh token, not the replayed one"
    );
}

/// The cross-process guard is only useful if the refresh re-reads the store
/// after taking it. This store rotates the grant while the guard is held, as
/// another process would just before releasing its own guard.
#[tokio::test]
async fn refresh_rereads_a_token_rotated_while_the_guard_was_acquired() {
    use turbomcp_auth::client::{CredentialStore, MemoryCredentialStore, StoreResult, TokenSet};

    struct RotatingStore {
        inner: MemoryCredentialStore,
        rotated: Mutex<Option<TokenSet>>,
    }

    impl CredentialStore for RotatingStore {
        fn load_client<'a>(
            &'a self,
            issuer: &'a str,
        ) -> futures::future::BoxFuture<
            'a,
            StoreResult<Option<turbomcp_auth::client::ClientCredentials>>,
        > {
            self.inner.load_client(issuer)
        }

        fn store_client<'a>(
            &'a self,
            issuer: &'a str,
            credentials: &'a turbomcp_auth::client::ClientCredentials,
        ) -> futures::future::BoxFuture<'a, StoreResult<()>> {
            self.inner.store_client(issuer, credentials)
        }

        fn load_tokens<'a>(
            &'a self,
            issuer: &'a str,
            resource: &'a str,
        ) -> futures::future::BoxFuture<'a, StoreResult<Option<TokenSet>>> {
            self.inner.load_tokens(issuer, resource)
        }

        fn store_tokens<'a>(
            &'a self,
            issuer: &'a str,
            resource: &'a str,
            tokens: &'a TokenSet,
        ) -> futures::future::BoxFuture<'a, StoreResult<()>> {
            self.inner.store_tokens(issuer, resource, tokens)
        }

        fn clear<'a>(&'a self, issuer: &'a str) -> futures::future::BoxFuture<'a, StoreResult<()>> {
            self.inner.clear(issuer)
        }

        fn refresh_guard<'a>(
            &'a self,
            issuer: &'a str,
            resource: &'a str,
        ) -> futures::future::BoxFuture<'a, StoreResult<Box<dyn Send + 'a>>> {
            Box::pin(async move {
                let guard = self.inner.refresh_guard(issuer, resource).await?;
                let rotated = self.rotated.lock().unwrap().take();
                if let Some(rotated) = rotated {
                    self.inner.store_tokens(issuer, resource, &rotated).await?;
                }
                Ok(guard)
            })
        }
    }

    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let rotated = serde_json::from_value(json!({
        "access_token": "rotated-access",
        "refresh_token": "rotated-refresh",
        "expires_at_epoch_secs": u64::MAX,
        "scopes": ["mcp:tools"],
    }))
    .unwrap();
    let store = Arc::new(RotatingStore {
        inner: MemoryCredentialStore::default(),
        rotated: Mutex::new(Some(rotated)),
    });
    let engine = engine(&base).with_store(store);
    let discovered = engine.discover(None).await.unwrap();
    let credentials = turbomcp_auth::client::ClientCredentials::public("client");
    let stale = serde_json::from_value(json!({
        "access_token": "stale-access",
        "refresh_token": "stale-refresh",
        "expires_at_epoch_secs": 0,
        "scopes": [],
    }))
    .unwrap();

    let refreshed = engine
        .refresh(&discovered, &credentials, &stale)
        .await
        .expect("the set stored under the guard is the live one");
    assert_eq!(refreshed.access_token.as_str(), "rotated-access");
    assert_eq!(
        refreshed.refresh_token.as_ref().map(|t| t.as_str()),
        Some("rotated-refresh")
    );
    assert!(
        state.lock().unwrap().token_forms.is_empty(),
        "a still-valid stored set must not be redeemed again"
    );
}

/// Refreshing a token set that never had a refresh token is a caller mistake
/// with an obvious remedy, so it must say so rather than fail somewhere inside
/// the token endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refreshing_without_a_refresh_token_says_what_to_do() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);

    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let mut tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();
    // An AS that issues no refresh token at all (a public client on a
    // short-lived grant) leaves the set in exactly this shape.
    tokens.refresh_token = None;
    state.lock().unwrap().token_forms.clear();

    let err = engine
        .refresh(&discovered, &credentials, &tokens)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("re-authorization required"),
        "got {err}"
    );
    assert!(
        state.lock().unwrap().token_forms.is_empty(),
        "nothing should reach the token endpoint"
    );
}

/// Discovery follows URLs the MCP server picks, so by default the engine
/// reaches public addresses only: a hostile server can't aim it at the
/// internal network. A loopback authorization server is refused until the
/// integrator opts out, and the error says how.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_default_the_engine_refuses_internal_addresses() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = OAuthClient::new(
        format!("{base}/mcp"),
        "http://127.0.0.1:19999/callback",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "turbomcp-test",
            vec!["http://127.0.0.1:19999/callback".to_owned()],
        )),
    );
    let err = engine.discover(None).await.unwrap_err();
    assert!(err.to_string().contains("NetworkPolicy"), "got {err}");
}

/// The metadata's `issuer` "MUST be identical to the issuer identifier used
/// to construct the well-known URL. If they differ, the client MUST NOT use
/// the metadata": a trailing `/` the resource didn't name is a difference.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_issuer_that_differs_by_a_trailing_slash_is_refused() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    state.lock().unwrap().issuer_override = Some(format!("{base}/"));
    let err = engine(&base).discover(None).await.unwrap_err();
    assert!(err.to_string().contains("issuer mismatch"), "{err}");
}

/// Discovery tries at most eight of the authorization servers a resource
/// names: each try is up to three fetches at hosts the document chose.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_tries_at_most_eight_authorization_servers() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    // Nothing listens on port 1, so each of these fails fast.
    let down = |n: usize| (0..n).map(|i| format!("http://127.0.0.1:1/as{i}"));
    state.lock().unwrap().authorization_servers_override =
        Some(down(7).chain([base.clone()]).collect());
    engine(&base)
        .discover(None)
        .await
        .expect("the eighth is tried");
    state.lock().unwrap().authorization_servers_override =
        Some(down(8).chain([base.clone()]).collect());
    engine(&base)
        .discover(None)
        .await
        .expect_err("the ninth is not");
}

/// Clients "MUST ... use the resource metadata URL from the parsed
/// WWW-Authenticate headers when present", on another origin too: what makes
/// the document trustworthy is that it names this resource (RFC 9728 §3.3).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_off_origin_resource_metadata_url_is_used() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    // A separate metadata host: another port is another origin.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let elsewhere = format!("http://{}", listener.local_addr().unwrap());
    let document = json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base.clone()],
        "scopes_supported": ["from-elsewhere"],
    });
    let app = axum::Router::new()
        .route(
            "/prm",
            get(move || {
                let document = document.clone();
                async move { axum::Json(document) }
            }),
        )
        .route(
            "/other",
            get(|| async {
                axum::Json(json!({
                    "resource": "https://other.example/mcp",
                    "authorization_servers": ["https://as.other.example"],
                }))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let challenge = turbomcp_auth::client::parse_bearer_challenge(&format!(
        r#"Bearer resource_metadata="{elsewhere}/prm""#
    ))
    .expect("a bearer challenge");
    let discovered = engine(&base)
        .discover(Some(&challenge))
        .await
        .expect("used the challenge's metadata URL");
    assert_eq!(
        discovered.resource.scopes_supported.as_deref(),
        Some(&["from-elsewhere".to_owned()][..])
    );

    // A document there that names another resource is still refused.
    let wrong = turbomcp_auth::client::parse_bearer_challenge(&format!(
        r#"Bearer resource_metadata="{elsewhere}/other""#
    ))
    .expect("a bearer challenge");
    let err = engine(&base).discover(Some(&wrong)).await.unwrap_err();
    assert!(
        err.to_string().contains("not the server being accessed"),
        "{err}"
    );
}

/// The URL comes from the server, so the fetch is under the network policy:
/// by default a challenge can't aim the client at a private or loopback
/// address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_resource_metadata_url_is_refused() {
    for url in [
        "https://10.0.0.7/.well-known/oauth-protected-resource",
        "https://127.0.0.1:1/.well-known/oauth-protected-resource",
    ] {
        let engine = OAuthClient::new(
            "https://mcp.example.com/mcp",
            "http://127.0.0.1:19999/callback",
            RegistrationStrategy::Dynamic(DynamicRegistration::native(
                "turbomcp-test",
                vec!["http://127.0.0.1:19999/callback".to_owned()],
            )),
        );
        let challenge = turbomcp_auth::client::parse_bearer_challenge(&format!(
            r#"Bearer resource_metadata="{url}""#
        ))
        .expect("a bearer challenge");
        let err = engine.discover(Some(&challenge)).await.unwrap_err();
        assert!(err.to_string().contains("NetworkPolicy"), "{url}: {err}");
    }
}

/// A store over [`MemoryCredentialStore`] whose reads or writes fail on
/// demand, as a file on a full disk or a keychain locked after sleep does.
#[derive(Default)]
struct FailingStore {
    inner: turbomcp_auth::client::MemoryCredentialStore,
    fail_reads: std::sync::atomic::AtomicBool,
    fail_writes: std::sync::atomic::AtomicBool,
}

impl FailingStore {
    fn check(
        &self,
        flag: &std::sync::atomic::AtomicBool,
    ) -> Result<(), turbomcp_auth::client::CredentialStoreError> {
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(turbomcp_auth::client::CredentialStoreError::new(
                "the keychain is locked",
            ));
        }
        Ok(())
    }
}

impl turbomcp_auth::client::CredentialStore for FailingStore {
    fn load_client<'a>(
        &'a self,
        issuer: &'a str,
    ) -> futures::future::BoxFuture<
        'a,
        turbomcp_auth::client::StoreResult<Option<turbomcp_auth::client::ClientCredentials>>,
    > {
        Box::pin(async move {
            self.check(&self.fail_reads)?;
            self.inner.load_client(issuer).await
        })
    }

    fn store_client<'a>(
        &'a self,
        issuer: &'a str,
        credentials: &'a turbomcp_auth::client::ClientCredentials,
    ) -> futures::future::BoxFuture<'a, turbomcp_auth::client::StoreResult<()>> {
        Box::pin(async move {
            self.check(&self.fail_writes)?;
            self.inner.store_client(issuer, credentials).await
        })
    }

    fn load_tokens<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
    ) -> futures::future::BoxFuture<
        'a,
        turbomcp_auth::client::StoreResult<Option<turbomcp_auth::client::TokenSet>>,
    > {
        Box::pin(async move {
            self.check(&self.fail_reads)?;
            self.inner.load_tokens(issuer, resource).await
        })
    }

    fn store_tokens<'a>(
        &'a self,
        issuer: &'a str,
        resource: &'a str,
        tokens: &'a turbomcp_auth::client::TokenSet,
    ) -> futures::future::BoxFuture<'a, turbomcp_auth::client::StoreResult<()>> {
        Box::pin(async move {
            self.check(&self.fail_writes)?;
            self.inner.store_tokens(issuer, resource, tokens).await
        })
    }

    fn clear<'a>(
        &'a self,
        issuer: &'a str,
    ) -> futures::future::BoxFuture<'a, turbomcp_auth::client::StoreResult<()>> {
        Box::pin(async move {
            self.check(&self.fail_writes)?;
            self.inner.clear(issuer).await
        })
    }
}

fn set(flag: &std::sync::atomic::AtomicBool, on: bool) {
    flag.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// A store that can't be read isn't an empty one: the flow stops with the
/// store's error instead of registering a second client (orphaning the
/// stored one) or redeeming a refresh token another process may have
/// rotated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_that_cant_be_read_stops_the_flow() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let store = Arc::new(FailingStore::default());
    let engine = engine(&base).with_store(store.clone());
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();
    assert_eq!(state.lock().unwrap().registrations.len(), 1);

    set(&store.fail_reads, true);
    let err = engine.credentials(&discovered).await.unwrap_err();
    assert!(
        matches!(err, turbomcp_auth::client::OAuthClientError::Store(_)),
        "{err:?}"
    );
    assert!(err.to_string().contains("keychain is locked"), "{err}");
    assert_eq!(
        state.lock().unwrap().registrations.len(),
        1,
        "registered again over a store it couldn't read"
    );
    let err = engine
        .refresh(&discovered, &credentials, &tokens)
        .await
        .unwrap_err();
    assert!(
        matches!(err, turbomcp_auth::client::OAuthClientError::Store(_)),
        "{err:?}"
    );
    assert_eq!(state.lock().unwrap().refreshes, 0, "redeemed blind");
    assert!(engine.stored_tokens(&discovered).await.is_err());
}

/// The server rotates the refresh token, and the store can't save the new
/// set. The refresh says so and hands back the new tokens, the only live
/// ones now, so the caller keeps using them and saves them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokens_the_store_cant_save_are_handed_back() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let store = Arc::new(FailingStore::default());
    let engine = engine(&base).with_store(store.clone());
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();

    set(&store.fail_writes, true);
    let err = engine
        .refresh(&discovered, &credentials, &tokens)
        .await
        .unwrap_err();
    let turbomcp_auth::client::OAuthClientError::TokensNotSaved {
        tokens: rotated, ..
    } = err
    else {
        panic!("expected TokensNotSaved, got {err:?}");
    };
    assert_eq!(rotated.access_token.as_str(), "access-2");
    assert_eq!(
        rotated.refresh_token.as_deref().map(String::as_str),
        Some("refresh-2")
    );

    // Saved again once the store works, the next run finds them.
    set(&store.fail_writes, false);
    engine.save_tokens(&discovered, &rotated).await.unwrap();
    let stored = engine.stored_tokens(&discovered).await.unwrap().unwrap();
    assert_eq!(stored.access_token.as_str(), "access-2");
}

/// A client the store can't save is still registered: `credentials` says so
/// and hands it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_the_store_cant_save_is_handed_back() {
    let base = spawn_mock(Shared::default()).await;
    let store = Arc::new(FailingStore::default());
    set(&store.fail_writes, true);
    let engine = engine(&base).with_store(store.clone());
    let discovered = engine.discover(None).await.unwrap();
    let err = engine.credentials(&discovered).await.unwrap_err();
    let turbomcp_auth::client::OAuthClientError::ClientNotSaved { credentials, .. } = err else {
        panic!("expected ClientNotSaved, got {err:?}");
    };
    assert_eq!(credentials.client_id, "dyn-client-1");
}

/// An access token this client can't present as a `Bearer` (a DPoP-bound
/// one, say) is refused by name, not sent as a bearer for the server to
/// reject in a 401 loop. `Bearer` in any case, or none at all, is accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_that_isnt_a_bearer_token_is_refused() {
    for (token_type, accepted) in [
        (Some("DPoP"), false),
        (Some("N_A"), false),
        (Some("Bearer"), true),
        (Some("BEARER"), true),
        (None, true),
    ] {
        let state = Shared::default();
        state.lock().unwrap().token_type = Some(token_type.map(str::to_owned));
        let base = spawn_mock(Arc::clone(&state)).await;
        let engine = engine(&base);
        let discovered = engine.discover(None).await.unwrap();
        let credentials = engine.credentials(&discovered).await.unwrap();
        let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
        let callback = browser(&pending.authorize_url).await;
        let result = engine
            .complete(&discovered, &credentials, pending, &callback)
            .await;
        if accepted {
            assert_eq!(result.unwrap().access_token.as_str(), "access-1");
        } else {
            let err = result.expect_err("a token that isn't a bearer token");
            assert!(
                err.to_string().contains(token_type.unwrap()),
                "{token_type:?}: {err}"
            );
            assert!(engine.stored_tokens(&discovered).await.unwrap().is_none());
        }
    }
}

/// RFC 7591 §3.2.1: registration answers with the metadata actually
/// registered. A server that registers the client as `client_secret_post`,
/// though its metadata lists Basic too, refuses Basic as `invalid_client`;
/// sending Basic dropped the client, registered it again, and failed again.
/// The method registered is the one used, for the code and the refresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_auth_method_a_client_registered_with_is_used() {
    for method in ["client_secret_post", "client_secret_basic"] {
        let state = Shared::default();
        state.lock().unwrap().registered_auth_method = Some(method.to_owned());
        let base = spawn_mock(Arc::clone(&state)).await;
        let engine = engine(&base);
        let discovered = engine.discover(None).await.unwrap();
        let credentials = engine.credentials(&discovered).await.unwrap();
        let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
        let callback = browser(&pending.authorize_url).await;
        let tokens = engine
            .complete(&discovered, &credentials, pending, &callback)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"));
        engine
            .refresh(&discovered, &credentials, &tokens)
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"));
        assert_eq!(state.lock().unwrap().registrations.len(), 1, "{method}");
        // A store keeps the method with the client, so a later run uses it.
        let stored = serde_json::to_value(&credentials).unwrap();
        assert_eq!(stored["token_endpoint_auth_method"], method);
    }
}

/// RFC 7523 client authentication for both halves of the authorization-code
/// lifecycle: the code exchange and the refresh that rotates the grant.
#[cfg(feature = "jwt")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_key_jwt_authenticates_code_exchange_and_refresh() {
    let state = Shared::default();
    state.lock().unwrap().registered_auth_method = Some("private_key_jwt".to_owned());
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base).with_private_key_jwt(
        turbomcp_auth::client::ClientAssertion::new(
            turbomcp_auth::SigningKey::from_secret(b"oauth-client-private-key-jwt-key")
                .expect("a non-empty HMAC key"),
            turbomcp_auth::Algorithm::HS256,
        )
        .with_key_id("oauth-client-key"),
    );
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();
    assert_eq!(
        credentials.client_auth_method(),
        Some(turbomcp_auth::client::ClientAuthMethod::PrivateKeyJwt)
    );
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .expect("code exchange authenticated by a signed assertion");
    engine
        .refresh(&discovered, &credentials, &tokens)
        .await
        .expect("refresh authenticated by a signed assertion");

    let state = state.lock().unwrap();
    assert_eq!(state.token_forms.len(), 2);
    for form in &state.token_forms {
        assert!(!form.contains_key("client_secret"));
        assert_eq!(
            form["client_assertion_type"],
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
        );
        assert!(form["client_assertion"].contains('.'));
    }
}

/// Cross-origin `authorization_endpoint` requires RFC 9207 `iss` even when
/// `authorization_response_iss_parameter_supported` is omitted, unless the
/// caller explicitly opts out via `with_allow_missing_response_issuer(true)`.
/// The opt-out never relaxes an advertised `iss` or a mismatched `iss`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_origin_authorization_endpoint_requires_iss_unless_opted_out() {
    // Separate listener on another port -> distinct origin for `/authorize`.
    let authz_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authz_base = format!("http://{}", authz_listener.local_addr().unwrap());
    let authz_app = axum::Router::new().route(
        "/authorize",
        get(|Query(params): Query<HashMap<String, String>>| async move {
            let redirect_uri = params["redirect_uri"].clone();
            let req_state = params["state"].clone();
            // Intentionally omit `iss` unless test adds one later.
            Redirect::to(&format!("{redirect_uri}?code=code-1&state={req_state}"))
        }),
    );
    let authz_task =
        tokio::spawn(async move { axum::serve(authz_listener, authz_app).await.unwrap() });

    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);
    let mut discovered = engine.discover(None).await.unwrap();
    // Point authorization_endpoint at the separate origin and drop `iss` advertisement.
    discovered.server.authorization_endpoint = format!("{authz_base}/authorize");
    discovered
        .server
        .authorization_response_iss_parameter_supported = Some(false);
    let credentials = engine.credentials(&discovered).await.unwrap();

    // 1. Default client refuses callback without `iss` on cross-origin flow.
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    assert!(callback.iss.is_none());
    let err = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("different origin") && err.to_string().contains("iss"),
        "{err}"
    );
    assert!(state.lock().unwrap().token_forms.is_empty());

    // 2. Callback with matching `iss` succeeds on default client.
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let mut callback = browser(&pending.authorize_url).await;
    // Register code on mock AS since `/authorize` ran on the cross-origin server.
    let challenge = url::Url::parse(&pending.authorize_url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "code_challenge")
        .unwrap()
        .1
        .into_owned();
    state
        .lock()
        .unwrap()
        .codes
        .insert("code-1".into(), challenge);
    callback.iss = Some(base.clone());
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .expect("matching iss succeeds");
    assert_eq!(tokens.access_token.as_str(), "access-1");

    // 3. Opting into `with_allow_missing_response_issuer(true)` allows missing
    // `iss` when unadvertised, but STILL rejects mismatched `iss` and advertised missing `iss`.
    let relaxed = engine.with_allow_missing_response_issuer(true);
    let pending = relaxed.begin(&discovered, &credentials, &[]).unwrap();
    let callback_no_iss = browser(&pending.authorize_url).await;
    let challenge = url::Url::parse(&pending.authorize_url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "code_challenge")
        .unwrap()
        .1
        .into_owned();
    state
        .lock()
        .unwrap()
        .codes
        .insert("code-1".into(), challenge);
    relaxed
        .complete(&discovered, &credentials, pending, &callback_no_iss)
        .await
        .expect("opt-out permits missing unadvertised iss");

    // Mismatched `iss` is STILL rejected even with opt-out.
    let pending = relaxed.begin(&discovered, &credentials, &[]).unwrap();
    let mut bad_iss_cb = browser(&pending.authorize_url).await;
    bad_iss_cb.iss = Some("https://attacker.example".into());
    let err = relaxed
        .complete(&discovered, &credentials, pending, &bad_iss_cb)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        turbomcp_auth::client::OAuthClientError::IssuerMismatch { .. }
    ));

    // Advertised `iss` is STILL required even with opt-out.
    discovered
        .server
        .authorization_response_iss_parameter_supported = Some(true);
    let pending = relaxed.begin(&discovered, &credentials, &[]).unwrap();
    let missing_cb = browser(&pending.authorize_url).await;
    let err = relaxed
        .complete(&discovered, &credentials, pending, &missing_cb)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("omitted"), "{err}");

    authz_task.abort();
}

/// `PendingAuthorization` binds `expected_token_endpoint`, `expected_client_id`,
/// and per-round `redirect_uri` so code exchange cannot be diverted to another
/// token endpoint or client, and ephemeral step-up loopback redirects send the
/// exact `redirect_uri` used in that round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_authorization_binds_token_endpoint_client_id_and_redirect_uri() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);
    let discovered = engine.discover(None).await.unwrap();
    let credentials = engine.credentials(&discovered).await.unwrap();

    // 1. Tampered `token_endpoint` between begin() and complete() is refused.
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let mut diverted = discovered.clone();
    diverted.server.token_endpoint = format!("{base}/evil-token");
    let err = engine
        .complete(&diverted, &credentials, pending, &callback)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("different token endpoint"),
        "{err}"
    );
    assert!(state.lock().unwrap().token_forms.is_empty());

    // 2. Changed `client_id` between begin() and complete() is refused.
    let pending = engine.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let other_creds = turbomcp_auth::client::ClientCredentials::public("other-client");
    let err = engine
        .complete(&discovered, &other_creds, pending, &callback)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("different client"), "{err}");
    assert!(state.lock().unwrap().token_forms.is_empty());

    // 3. Per-round `begin_with_redirect_uri` records and sends that exact URI.
    let step_up_redirect = "http://127.0.0.1:28888/step-up";
    let pending = engine
        .begin_with_redirect_uri(
            &discovered,
            &credentials,
            &["files:write".into()],
            step_up_redirect,
        )
        .unwrap();
    assert_eq!(pending.redirect_uri(), step_up_redirect);
    let callback = browser(&pending.authorize_url).await;
    let tokens = engine
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .expect("per-round redirect_uri succeeds");
    assert_eq!(tokens.access_token.as_str(), "access-1");
    let s = state.lock().unwrap();
    assert_eq!(
        s.authorize_queries.last().unwrap()["redirect_uri"],
        step_up_redirect
    );
    assert_eq!(
        s.token_forms.last().unwrap()["redirect_uri"],
        step_up_redirect
    );
}

/// `OAuthClient::with_expected_issuer` filters `authorization_servers` before
/// probing metadata, rejects absent expected issuers with `IssuerChanged`, and
/// guards `credentials`/`begin`/`complete`/`refresh`/`stored_tokens`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_expected_issuer_pins_discovery_and_every_flow_step() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let untrusted_hits = Arc::new(AtomicUsize::new(0));
    let untrusted_counter = Arc::clone(&untrusted_hits);
    let untrusted_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let untrusted_base = format!("http://{}", untrusted_listener.local_addr().unwrap());
    let untrusted_app = axum::Router::new().fallback(move || {
        let counter = Arc::clone(&untrusted_counter);
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            StatusCode::NOT_FOUND
        }
    });
    let untrusted_task = tokio::spawn(async move {
        axum::serve(untrusted_listener, untrusted_app)
            .await
            .unwrap()
    });

    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    // Advertise untrusted AS FIRST, honest AS SECOND.
    state.lock().unwrap().authorization_servers_override =
        Some(vec![untrusted_base.clone(), base.clone()]);

    // Pinned to `base`: skips `untrusted_base` without probing it!
    let pinned = engine(&base).with_expected_issuer(&base);
    let discovered = pinned.discover(None).await.expect("discovered pinned AS");
    assert_eq!(discovered.server.issuer, base);
    assert_eq!(
        untrusted_hits.load(Ordering::SeqCst),
        0,
        "untrusted AS must never be probed when expected_issuer is pinned"
    );

    // Pinned to an absent issuer: fails with IssuerChanged without probing untrusted AS.
    let wrong_pin = engine(&base).with_expected_issuer("https://expected.example");
    let err = wrong_pin.discover(None).await.unwrap_err();
    assert!(
        matches!(
            err,
            turbomcp_auth::client::OAuthClientError::IssuerChanged { .. }
        ),
        "{err}"
    );
    assert_eq!(untrusted_hits.load(Ordering::SeqCst), 0);

    // Every downstream method refuses a `Discovered` from another issuer.
    let credentials = pinned.credentials(&discovered).await.unwrap();
    let pending = pinned.begin(&discovered, &credentials, &[]).unwrap();
    let callback = browser(&pending.authorize_url).await;
    let tokens = pinned
        .complete(&discovered, &credentials, pending, &callback)
        .await
        .unwrap();

    assert!(matches!(
        wrong_pin.credentials(&discovered).await,
        Err(turbomcp_auth::client::OAuthClientError::IssuerChanged { .. })
    ));
    assert!(matches!(
        wrong_pin.begin(&discovered, &credentials, &[]),
        Err(turbomcp_auth::client::OAuthClientError::IssuerChanged { .. })
    ));
    let pending2 = pinned.begin(&discovered, &credentials, &[]).unwrap();
    assert!(matches!(
        wrong_pin
            .complete(&discovered, &credentials, pending2, &callback)
            .await,
        Err(turbomcp_auth::client::OAuthClientError::IssuerChanged { .. })
    ));
    assert!(matches!(
        wrong_pin.refresh(&discovered, &credentials, &tokens).await,
        Err(turbomcp_auth::client::OAuthClientError::IssuerChanged { .. })
    ));
    assert!(matches!(
        wrong_pin.stored_tokens(&discovered).await,
        Err(turbomcp_auth::client::OAuthClientError::IssuerChanged { .. })
    ));

    untrusted_task.abort();
}

/// Empty or whitespace-only `client_id` is refused in `begin`, `complete`, and
/// `refresh`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_client_id_is_rejected_in_oauth_flow() {
    let state = Shared::default();
    let base = spawn_mock(Arc::clone(&state)).await;
    let engine = engine(&base);
    let discovered = engine.discover(None).await.unwrap();
    let bad_creds = turbomcp_auth::client::ClientCredentials::public("   ");
    assert!(matches!(
        engine.begin(&discovered, &bad_creds, &[]),
        Err(turbomcp_auth::client::OAuthClientError::Registration(_))
    ));
    let fake_tokens: turbomcp_auth::client::TokenSet = serde_json::from_value(json!({
        "access_token": "at",
        "refresh_token": "rt",
        "expires_at_epoch_secs": null,
        "scopes": [],
    }))
    .unwrap();
    assert!(matches!(
        engine.refresh(&discovered, &bad_creds, &fake_tokens).await,
        Err(turbomcp_auth::client::OAuthClientError::Registration(_))
    ));
}
