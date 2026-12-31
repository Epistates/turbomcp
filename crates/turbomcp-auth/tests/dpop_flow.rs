//! End-to-end RFC 9449 / SEP-1932 DPoP integration tests across all four
//! OAuth 2.1 client engines: `OAuthClient`, `MachineAuthorization`,
//! `EnterpriseAuthorization`, and `WorkloadIdentityAuthorization`.
#![cfg(feature = "oauth-client")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use turbomcp_auth::NetworkPolicy;
use turbomcp_auth::Zeroizing;
use turbomcp_auth::client::{
    CallbackParams, ClientCredentials, DpopAlgorithm, DpopKey, DpopMode, DpopSigner,
    DynamicRegistration, EnterpriseAuthorization, ID_JAG_PROFILE, IdentityAssertion,
    IdentityProvider, MachineAuthorization, OAuthClient, OAuthClientError, RegistrationStrategy,
    WorkloadAssertionSource, WorkloadIdentityAuthorization, dpop::jwk_thumbprint,
};

#[derive(Default)]
struct MockAsState {
    base: String,
    algs: Option<Vec<String>>,
    rs_algs: Option<Vec<String>>,
    rs_dpop_required: bool,
    require_nonce: Option<String>,
    rotate_nonce_on_2xx: Option<String>,
    issued_token_type: Option<String>,
    seen_authorize_dpop_jkt: Vec<String>,
    seen_token_proofs: Vec<(HeaderMap, HashMap<String, String>)>,
}

fn decode_jwt_parts(jwt: &str) -> (Value, Value) {
    let mut parts = jwt.split('.');
    let header: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts.next().unwrap()).unwrap()).unwrap();
    let payload: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts.next().unwrap()).unwrap()).unwrap();
    assert!(parts.next().is_some(), "JWT must have signature segment");
    (header, payload)
}

fn encode_mock_jwt(header: &Value, payload: &Value) -> String {
    format!(
        "{}.{}.mock-sig",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap()),
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap()),
    )
}

fn mock_id_jag(
    idp_issuer: &str,
    audience: &str,
    resource: &str,
    client_id: &str,
    scope: Option<&str>,
) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({
        "iss": idp_issuer,
        "aud": audience,
        "sub": "alice@corp.example",
        "client_id": client_id,
        "jti": "jag-1",
        "iat": now,
        "exp": now + 300,
        "resource": resource,
    });
    if let Some(scope) = scope {
        claims["scope"] = json!(scope);
    }
    encode_mock_jwt(
        &json!({ "alg": "RS256", "typ": "oauth-id-jag+jwt" }),
        &claims,
    )
}

async fn spawn_mock_as(state: Arc<Mutex<MockAsState>>) -> String {
    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(|State(st): State<Arc<Mutex<MockAsState>>>| async move {
                let s = st.lock().unwrap();
                let mut doc = json!({
                    "resource": format!("{}/mcp", s.base),
                    "authorization_servers": [s.base],
                    "scopes_supported": ["mcp:tools"],
                });
                if let Some(rs_algs) = &s.rs_algs {
                    doc["dpop_signing_alg_values_supported"] = json!(rs_algs);
                }
                if s.rs_dpop_required {
                    doc["dpop_bound_access_tokens_required"] = json!(true);
                }
                Json(doc)
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(|State(st): State<Arc<Mutex<MockAsState>>>| async move {
                let s = st.lock().unwrap();
                let mut doc = json!({
                    "issuer": s.base,
                    "authorization_endpoint": format!("{}/authorize", s.base),
                    "token_endpoint": format!("{}/token", s.base),
                    "registration_endpoint": format!("{}/register", s.base),
                    "code_challenge_methods_supported": ["S256"],
                    "grant_types_supported": [
                        "authorization_code",
                        "refresh_token",
                        "client_credentials",
                        "urn:ietf:params:oauth:grant-type:token-exchange",
                        "urn:ietf:params:oauth:grant-type:jwt-bearer",
                    ],
                    "authorization_grant_profiles_supported": [ID_JAG_PROFILE],
                    "token_endpoint_auth_methods_supported": [
                        "none",
                        "client_secret_basic",
                        "client_secret_post",
                        "private_key_jwt",
                    ],
                });
                if let Some(algs) = &s.algs {
                    doc["dpop_signing_alg_values_supported"] = json!(algs);
                }
                Json(doc)
            }),
        )
        .route(
            "/register",
            post(|| async {
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "client_id": "dyn-client",
                        "token_endpoint_auth_method": "none",
                    })),
                )
            }),
        )
        .route(
            "/authorize",
            get(
                |State(st): State<Arc<Mutex<MockAsState>>>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    if let Some(jkt) = q.get("dpop_jkt") {
                        st.lock().unwrap().seen_authorize_dpop_jkt.push(jkt.clone());
                    }
                    let redirect = q.get("redirect_uri").unwrap();
                    let state = q.get("state").unwrap();
                    let iss = st.lock().unwrap().base.clone();
                    Redirect::temporary(&format!("{redirect}?code=code-1&state={state}&iss={iss}"))
                },
            ),
        )
        .route(
            "/idp/token",
            post(
                |State(st): State<Arc<Mutex<MockAsState>>>,
                 Form(form): Form<HashMap<String, String>>| async move {
                    let base = st.lock().unwrap().base.clone();
                    let scope = form.get("scope").map(String::as_str);
                    let jag = mock_id_jag(
                        &format!("{base}/idp"),
                        form.get("audience").unwrap(),
                        form.get("resource").unwrap(),
                        "mcp-client",
                        scope,
                    );
                    let mut body = json!({
                        "access_token": jag,
                        "issued_token_type": "urn:ietf:params:oauth:token-type:id-jag",
                        "token_type": "N_A",
                    });
                    if let Some(scope) = scope {
                        body["scope"] = json!(scope);
                    }
                    Json(body)
                },
            ),
        )
        .route(
            "/token",
            post(
                |State(st): State<Arc<Mutex<MockAsState>>>,
                 headers: HeaderMap,
                 Form(form): Form<HashMap<String, String>>| async move {
                    let (required_nonce, rotate_nonce, issued_type, base) = {
                        let mut s = st.lock().unwrap();
                        s.seen_token_proofs.push((headers.clone(), form.clone()));
                        (
                            s.require_nonce.clone(),
                            s.rotate_nonce_on_2xx.clone(),
                            s.issued_token_type.clone(),
                            s.base.clone(),
                        )
                    };
                    if let Some(expected_nonce) = required_nonce {
                        let got = headers
                            .get("dpop")
                            .and_then(|v| v.to_str().ok())
                            .map(|jwt| decode_jwt_parts(jwt).1)
                            .and_then(|claims| claims["nonce"].as_str().map(str::to_owned));
                        if got.as_deref() != Some(expected_nonce.as_str()) {
                            return (
                                StatusCode::BAD_REQUEST,
                                [("dpop-nonce", expected_nonce)],
                                Json(json!({
                                    "error": "use_dpop_nonce",
                                    "error_description": "nonce required",
                                })),
                            )
                                .into_response();
                        }
                    }
                    let token_type = issued_type.unwrap_or_else(|| {
                        if headers.contains_key("dpop") {
                            "DPoP".to_owned()
                        } else {
                            "Bearer".to_owned()
                        }
                    });
                    let mut body = json!({
                        "access_token": format!("tok-for-{base}"),
                        "token_type": token_type,
                        "expires_in": 3600,
                    });
                    let grant_type = form.get("grant_type").map(String::as_str);
                    if grant_type != Some("urn:ietf:params:oauth:grant-type:jwt-bearer") {
                        body["refresh_token"] = json!("rt-1");
                    }
                    if grant_type == Some("urn:ietf:params:oauth:grant-type:token-exchange") {
                        body["issued_token_type"] =
                            json!("urn:ietf:params:oauth:token-type:access_token");
                    }
                    let mut resp_headers = HeaderMap::new();
                    if let Some(next_nonce) = rotate_nonce {
                        resp_headers.insert("dpop-nonce", next_nonce.parse().unwrap());
                    }
                    (StatusCode::OK, resp_headers, Json(body)).into_response()
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    state.lock().unwrap().base.clone_from(&base);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn follow_authorize(url: &str) -> CallbackParams {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = http.get(url).send().await.unwrap();
    let loc = resp.headers().get("location").unwrap().to_str().unwrap();
    CallbackParams::from_query(loc)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_client_negotiates_dpop_retries_nonce_rotates_and_binds_code() {
    let state = Arc::new(Mutex::new(MockAsState {
        algs: Some(vec!["none".into(), "HS256".into(), "ES256".into()]),
        require_nonce: Some("as-nonce-1".into()),
        rotate_nonce_on_2xx: Some("as-nonce-2".into()),
        ..Default::default()
    }));
    let base = spawn_mock_as(Arc::clone(&state)).await;
    let resource = format!("{base}/mcp");
    let client = OAuthClient::new(
        &resource,
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-test",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_dpop_code_binding(true);

    let discovered = client.discover(None).await.unwrap();
    let creds = client.credentials(&discovered).await.unwrap();
    let pending = client
        .begin(&discovered, &creds, &["mcp:tools".into()])
        .unwrap();
    let cb = follow_authorize(&pending.authorize_url).await;
    let tokens = client
        .complete(&discovered, &creds, pending, &cb)
        .await
        .unwrap();

    assert!(tokens.is_dpop());
    let jkt = tokens.dpop_jkt.clone().unwrap();

    // Update AS required nonce to the rotated value advertised on the 200 response.
    state.lock().unwrap().require_nonce = Some("as-nonce-2".into());
    let refreshed = client.refresh(&discovered, &creds, &tokens).await.unwrap();
    assert_eq!(refreshed.dpop_jkt.as_deref(), Some(jkt.as_str()));

    let st = state.lock().unwrap();
    assert_eq!(st.seen_authorize_dpop_jkt, vec![jkt.clone()]);
    // Attempt 1 (no nonce) -> 400 use_dpop_nonce; Attempt 2 (as-nonce-1) -> 200 (rotate as-nonce-2);
    // Refresh (proactively carries as-nonce-2!) -> 200 in 1 shot.
    assert_eq!(st.seen_token_proofs.len(), 3);
    let mut jtis = Vec::new();
    for (idx, (headers, _)) in st.seen_token_proofs.iter().enumerate() {
        let proof = headers.get("dpop").unwrap().to_str().unwrap();
        let (hdr, claims) = decode_jwt_parts(proof);
        assert_eq!(hdr["typ"], "dpop+jwt");
        assert_eq!(hdr["alg"], "ES256");
        assert_eq!(jwk_thumbprint(&hdr["jwk"]).unwrap(), jkt);
        assert_eq!(claims["htm"], "POST");
        assert_eq!(claims["htu"], format!("{base}/token"));
        jtis.push(claims["jti"].as_str().unwrap().to_owned());
        match idx {
            0 => assert!(claims.get("nonce").is_none()),
            1 => assert_eq!(claims["nonce"], "as-nonce-1"),
            2 => assert_eq!(claims["nonce"], "as-nonce-2"),
            _ => unreachable!(),
        }
    }
    assert_ne!(jtis[0], jtis[1]);
    assert_ne!(jtis[1], jtis[2]);
    assert_ne!(jtis[0], jtis[2]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dpop_mode_required_and_disabled_enforce_downgrade_protection() {
    // 1. Required refuses AS without dpop_signing_alg_values_supported.
    let no_dpop_state = Arc::new(Mutex::new(MockAsState::default()));
    let no_dpop_base = spawn_mock_as(Arc::clone(&no_dpop_state)).await;
    let req_client = OAuthClient::new(
        format!("{no_dpop_base}/mcp"),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-req",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_dpop_mode(DpopMode::Required);
    let discovered = req_client.discover(None).await.unwrap();
    let creds = req_client.credentials(&discovered).await.unwrap();
    let pending = req_client.begin(&discovered, &creds, &[]).unwrap();
    let cb = follow_authorize(&pending.authorize_url).await;
    assert!(matches!(
        req_client.complete(&discovered, &creds, pending, &cb).await,
        Err(OAuthClientError::Discovery(_))
    ));

    // 2. Required refuses Bearer downgrade from an AS that advertises ES256.
    let downgrade_state = Arc::new(Mutex::new(MockAsState {
        algs: Some(vec!["ES256".into()]),
        issued_token_type: Some("Bearer".into()),
        ..Default::default()
    }));
    let downgrade_base = spawn_mock_as(Arc::clone(&downgrade_state)).await;
    let req_client = OAuthClient::new(
        format!("{downgrade_base}/mcp"),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-req",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_dpop_mode(DpopMode::Required);
    let discovered = req_client.discover(None).await.unwrap();
    let creds = req_client.credentials(&discovered).await.unwrap();
    let pending = req_client.begin(&discovered, &creds, &[]).unwrap();
    let cb = follow_authorize(&pending.authorize_url).await;
    assert!(matches!(
        req_client.complete(&discovered, &creds, pending, &cb).await,
        Err(OAuthClientError::UnsupportedTokenType(_))
    ));

    // 3. Disabled sends no DPoP header on a non-requiring resource.
    let opt_state = Arc::new(Mutex::new(MockAsState {
        algs: Some(vec!["ES256".into()]),
        ..Default::default()
    }));
    let opt_base = spawn_mock_as(Arc::clone(&opt_state)).await;
    let disabled_client = OAuthClient::new(
        format!("{opt_base}/mcp"),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Dynamic(DynamicRegistration::native(
            "dpop-off",
            vec!["http://127.0.0.1:9999/cb".into()],
        )),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
    .with_dpop_mode(DpopMode::Disabled);
    let discovered = disabled_client.discover(None).await.unwrap();
    let creds = disabled_client.credentials(&discovered).await.unwrap();
    let pending = disabled_client.begin(&discovered, &creds, &[]).unwrap();
    let cb = follow_authorize(&pending.authorize_url).await;
    let tokens = disabled_client
        .complete(&discovered, &creds, pending, &cb)
        .await
        .unwrap();
    assert!(!tokens.is_dpop());
    assert!(
        !opt_state.lock().unwrap().seen_token_proofs[0]
            .0
            .contains_key("dpop")
    );

    // 4. Disabled fails if PRM declares dpop_bound_access_tokens_required: true.
    opt_state.lock().unwrap().rs_dpop_required = true;
    let discovered = disabled_client.discover(None).await.unwrap();
    let pending = disabled_client.begin(&discovered, &creds, &[]).unwrap();
    let cb = follow_authorize(&pending.authorize_url).await;
    assert!(matches!(
        disabled_client
            .complete(&discovered, &creds, pending, &cb)
            .await,
        Err(OAuthClientError::Discovery(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_enterprise_and_workload_flows_support_dpop_and_fresh_assertions() {
    let state = Arc::new(Mutex::new(MockAsState {
        algs: Some(vec!["ES256".into(), "EdDSA".into()]),
        require_nonce: Some("m-nonce".into()),
        ..Default::default()
    }));
    let base = spawn_mock_as(Arc::clone(&state)).await;
    let resource = format!("{base}/mcp");

    // MachineAuthorization with private_key_jwt + external DpopSigner wrapper.
    struct WrappedSigner(DpopKey);
    impl DpopSigner for WrappedSigner {
        fn algorithm(&self) -> &str {
            DpopSigner::algorithm(&self.0)
        }
        fn public_jwk(&self) -> Value {
            DpopSigner::public_jwk(&self.0)
        }
        fn thumbprint(&self) -> String {
            DpopSigner::thumbprint(&self.0)
        }
        fn sign_jws<'a>(
            &'a self,
            signing_input: &'a [u8],
        ) -> BoxFuture<'a, Result<Vec<u8>, OAuthClientError>> {
            self.0.sign_jws(signing_input)
        }
    }
    let dpop_key = DpopKey::generate(DpopAlgorithm::EdDSA).unwrap();
    let expected_jkt = dpop_key.thumbprint().to_owned();
    let client_key =
        turbomcp_auth::SigningKey::from_secret(b"test-hmac-key-for-private-key-jwt").unwrap();
    let machine = MachineAuthorization::new(&resource, &base, ClientCredentials::public("svc"))
        .with_network_policy(NetworkPolicy::default())
        .unwrap()
        .with_private_key_jwt(turbomcp_auth::client::ClientAssertion::new(
            client_key,
            turbomcp_auth::Algorithm::HS256,
        ))
        .with_dpop_signer(Arc::new(WrappedSigner(dpop_key)));
    let discovered = machine.discover(None).await.unwrap();
    let tokens = machine
        .client_credentials(&discovered, &["mcp:tools".into()])
        .await
        .unwrap();
    assert_eq!(tokens.dpop_jkt.as_deref(), Some(expected_jkt.as_str()));
    {
        let st = state.lock().unwrap();
        assert_eq!(st.seen_token_proofs.len(), 2);
        let (_, a1) = decode_jwt_parts(&st.seen_token_proofs[0].1["client_assertion"]);
        let (_, a2) = decode_jwt_parts(&st.seen_token_proofs[1].1["client_assertion"]);
        assert_ne!(
            a1["jti"], a2["jti"],
            "private_key_jwt assertion must be re-minted with a fresh jti on DPoP nonce retry"
        );
    }

    // EnterpriseAuthorization redeems ID-JAG with DPoP.
    let idp = IdentityProvider::with_issuer(
        format!("{base}/idp"),
        format!("{base}/idp/token"),
        ClientCredentials::confidential("idp-client", "idp-secret"),
    );
    let enterprise = EnterpriseAuthorization::new(
        &resource,
        &base,
        idp,
        ClientCredentials::public("mcp-client"),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let ent_tokens = enterprise
        .authorize(&IdentityAssertion::id_token("id-tok"), None)
        .await
        .unwrap();
    assert!(ent_tokens.is_dpop());

    // WorkloadIdentityAuthorization exchanges jwt-bearer with DPoP.
    struct StaticWif;
    impl WorkloadAssertionSource for StaticWif {
        fn workload_assertion<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>> {
            Box::pin(std::future::ready(Ok(Zeroizing::new("wif.jwt.sig".into()))))
        }
    }
    let wif = WorkloadIdentityAuthorization::new(&resource, &base)
        .with_network_policy(NetworkPolicy::default())
        .unwrap();
    let wif_tokens = wif.authorize(&StaticWif, None).await.unwrap();
    assert!(wif_tokens.is_dpop());
}
