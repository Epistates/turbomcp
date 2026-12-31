//! Coordinated OAuth bearer-source session tests:
//! - `OAuthSession` live AS migration without looping refreshes against the old AS
//! - `OAuthSession::restore()` eager hydration without probing the MCP endpoint
//! - Lock-free proactive refresh in `OAuthSession::bearer()`
//! - `EnterpriseSession` 403 step-up preserving prior scopes
//! - `MachineSession` 401 rediscovery even without `resource_metadata`
//! - `WorkloadSession` end-to-end WIF `jwt-bearer` flow, 401 rediscovery, and 403 step-up

#![cfg(all(feature = "oauth", feature = "http-server"))]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use base64::Engine as _;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;
use turbomcp_auth::NetworkPolicy;
use turbomcp_auth::client::{
    CallbackParams, ClientCredentials, CredentialStore, EnterpriseAuthorization, ID_JAG_PROFILE,
    IdentityAssertion, IdentityProvider, MachineAuthorization, MemoryCredentialStore, OAuthClient,
    OAuthClientError, RegistrationStrategy, TokenSet, WorkloadAssertionSource,
    WorkloadIdentityAuthorization,
};
use turbomcp_transport_http::BearerSource;
use turbomcp_transport_http::oauth::{
    AssertionSource, AuthorizationHandler, EnterpriseSession, MachineSession, OAuthSession,
    WorkloadSession,
};
use zeroize::Zeroizing;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn encode_jwt(header: &Value, claims: &Value) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.{}",
        b64.encode(header.to_string()),
        b64.encode(claims.to_string()),
        b64.encode(b"synthetic-sig"),
    )
}

struct AutoConsent {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl AuthorizationHandler for AutoConsent {
    async fn authorize(&self, url: &str) -> Result<CallbackParams, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
        let state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
            .ok_or("missing state")?;
        // Derive issuer from the authorize URL's path prefix (`/as1/...` or `/as2/...`).
        let origin = format!(
            "{}://{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap(),
            parsed.port().map(|p| format!(":{p}")).unwrap_or_default()
        );
        let prefix = parsed
            .path()
            .strip_suffix("/authorize")
            .unwrap_or(parsed.path());
        let iss = format!("{origin}{prefix}");
        let cb_url = reqwest::Url::parse_with_params(
            "http://127.0.0.1:9999/cb",
            &[
                ("code", format!("code-for-{prefix}")),
                ("state", state),
                ("iss", iss),
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(CallbackParams::from_query(cb_url.as_str()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_session_as_migration_rediscovers_instead_of_refresh_looping_old_as() {
    #[derive(Default)]
    struct Mock {
        migrated: AtomicBool,
        as1_refreshes: AtomicUsize,
        as2_exchanges: AtomicUsize,
    }
    let mock = Arc::new(Mock::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(|State((m, base)): State<(Arc<Mock>, String)>| async move {
                let active_as = if m.migrated.load(Ordering::SeqCst) {
                    format!("{base}/as2")
                } else {
                    format!("{base}/as1")
                };
                axum::Json(json!({
                    "resource": format!("{base}/mcp"),
                    "authorization_servers": [active_as],
                    "scopes_supported": ["mcp:read"],
                }))
            }),
        )
        .route(
            "/meta-v2",
            get(|State((_, base)): State<(Arc<Mock>, String)>| async move {
                axum::Json(json!({
                    "resource": format!("{base}/mcp"),
                    "authorization_servers": [format!("{base}/as2")],
                    "scopes_supported": ["mcp:read"],
                }))
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server/as1",
            get(|State((_, base)): State<(Arc<Mock>, String)>| async move {
                axum::Json(json!({
                    "issuer": format!("{base}/as1"),
                    "authorization_endpoint": format!("{base}/as1/authorize"),
                    "token_endpoint": format!("{base}/as1/token"),
                    "code_challenge_methods_supported": ["S256"],
                    "authorization_response_iss_parameter_supported": true,
                }))
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server/as2",
            get(|State((_, base)): State<(Arc<Mock>, String)>| async move {
                axum::Json(json!({
                    "issuer": format!("{base}/as2"),
                    "authorization_endpoint": format!("{base}/as2/authorize"),
                    "token_endpoint": format!("{base}/as2/token"),
                    "code_challenge_methods_supported": ["S256"],
                    "authorization_response_iss_parameter_supported": true,
                }))
            }),
        )
        .route(
            "/as1/token",
            post(
                |State((m, _)): State<(Arc<Mock>, String)>,
                 Form(form): Form<HashMap<String, String>>| async move {
                    if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
                        let n = m.as1_refreshes.fetch_add(1, Ordering::SeqCst) + 1;
                        return axum::Json(json!({
                            "access_token": format!("as1-refreshed-{n}"),
                            "refresh_token": "as1-rt",
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "scope": "mcp:read",
                        }));
                    }
                    axum::Json(json!({
                        "access_token": "as1-initial",
                        "refresh_token": "as1-rt",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": "mcp:read",
                    }))
                },
            ),
        )
        .route(
            "/as2/token",
            post(|State((m, _)): State<(Arc<Mock>, String)>| async move {
                m.as2_exchanges.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({
                    "access_token": "as2-token",
                    "refresh_token": "as2-rt",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "scope": "mcp:read",
                }))
            }),
        )
        .with_state((Arc::clone(&mock), base.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // Scenario A: same resource_metadata URL now advertises AS-2.
    let engine = OAuthClient::new(
        format!("{base}/mcp"),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Chain(vec![
            RegistrationStrategy::preregistered(
                ClientCredentials::public("client-as1"),
                format!("{base}/as1"),
            ),
            RegistrationStrategy::preregistered(
                ClientCredentials::public("client-as2"),
                format!("{base}/as2"),
            ),
        ]),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let handler = Arc::new(AutoConsent {
        calls: AtomicUsize::new(0),
    });
    let session = OAuthSession::new(
        engine,
        Arc::clone(&handler) as Arc<dyn AuthorizationHandler>,
    );

    // Initial login against AS-1.
    let meta_url = format!("{base}/.well-known/oauth-protected-resource/mcp");
    let hdr = format!("Bearer resource_metadata=\"{meta_url}\"");
    assert!(session.on_challenge(401, Some(&hdr), None).await.unwrap());
    assert_eq!(session.bearer().await.unwrap().as_str(), "as1-initial");

    // Now resource server migrates to AS-2 (keeping same resource_metadata URL).
    mock.migrated.store(true, Ordering::SeqCst);
    // 1st 401: tries 1 refresh against AS-1 -> gets `as1-refreshed-1`.
    assert!(
        session
            .on_challenge(401, Some(&hdr), Some("as1-initial"))
            .await
            .unwrap()
    );
    assert_eq!(session.bearer().await.unwrap().as_str(), "as1-refreshed-1");
    assert_eq!(mock.as1_refreshes.load(Ordering::SeqCst), 1);

    // 2nd 401 rejecting `as1-refreshed-1`: MUST NOT refresh AS-1 again — discovers AS-2!
    assert!(
        session
            .on_challenge(401, Some(&hdr), Some("as1-refreshed-1"))
            .await
            .unwrap()
    );
    assert_eq!(session.bearer().await.unwrap().as_str(), "as2-token");
    assert_eq!(
        mock.as1_refreshes.load(Ordering::SeqCst),
        1,
        "must not loop refreshing old AS after refreshed token is rejected"
    );
    assert_eq!(mock.as2_exchanges.load(Ordering::SeqCst), 1);

    // Scenario B: `challenge.resource_metadata` URL changes -> skips old-AS refresh immediately!
    mock.migrated.store(false, Ordering::SeqCst);
    mock.as1_refreshes.store(0, Ordering::SeqCst);
    mock.as2_exchanges.store(0, Ordering::SeqCst);

    let engine2 = OAuthClient::new(
        format!("{base}/mcp"),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::Chain(vec![
            RegistrationStrategy::preregistered(
                ClientCredentials::public("client-as1"),
                format!("{base}/as1"),
            ),
            RegistrationStrategy::preregistered(
                ClientCredentials::public("client-as2"),
                format!("{base}/as2"),
            ),
        ]),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let session2 = OAuthSession::new(
        engine2,
        Arc::new(AutoConsent {
            calls: AtomicUsize::new(0),
        }),
    );
    assert!(session2.on_challenge(401, Some(&hdr), None).await.unwrap());
    assert_eq!(session2.bearer().await.unwrap().as_str(), "as1-initial");

    let new_hdr = format!("Bearer resource_metadata=\"{base}/meta-v2\"");
    assert!(
        session2
            .on_challenge(401, Some(&new_hdr), Some("as1-initial"))
            .await
            .unwrap()
    );
    assert_eq!(session2.bearer().await.unwrap().as_str(), "as2-token");
    assert_eq!(
        mock.as1_refreshes.load(Ordering::SeqCst),
        0,
        "changed resource_metadata must discover first with zero old-AS refreshes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_session_restore_and_lock_free_proactive_refresh() {
    let mcp_probes = Arc::new(AtomicUsize::new(0));
    let refresh_entered = Arc::new(Notify::new());
    let refresh_release = Arc::new(Notify::new());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let app = Router::new()
        .route(
            "/mcp",
            get({
                let mcp_probes = Arc::clone(&mcp_probes);
                move || async move {
                    mcp_probes.fetch_add(1, Ordering::SeqCst);
                    StatusCode::UNAUTHORIZED
                }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let base = base.clone();
                move || async move {
                    axum::Json(json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [base],
                        "scopes_supported": ["mcp:read"],
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let base = base.clone();
                move || async move {
                    axum::Json(json!({
                        "issuer": base,
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "code_challenge_methods_supported": ["S256"],
                    }))
                }
            }),
        )
        .route(
            "/token",
            post({
                let entered = Arc::clone(&refresh_entered);
                let release = Arc::clone(&refresh_release);
                move || async move {
                    entered.notify_waiters();
                    release.notified().await;
                    axum::Json(json!({
                        "access_token": "proactively-refreshed",
                        "refresh_token": "rt-2",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": "mcp:read",
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let store = Arc::new(MemoryCredentialStore::default());
    let resource = format!("{base}/mcp");
    let stored_fresh: TokenSet = serde_json::from_value(json!({
        "access_token": "restored-fresh",
        "refresh_token": "rt-1",
        "expires_at_epoch_secs": now_secs() + 600,
        "scopes": ["mcp:read"],
    }))
    .unwrap();
    store
        .store_tokens(&base, &resource, &stored_fresh)
        .await
        .unwrap();

    let engine = OAuthClient::new(
        resource.clone(),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::preregistered(ClientCredentials::public("c-1"), base.clone()),
    )
    .with_store(Arc::clone(&store) as Arc<dyn CredentialStore>)
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let session = OAuthSession::new(
        engine,
        Arc::new(AutoConsent {
            calls: AtomicUsize::new(0),
        }),
    );

    assert!(session.restore().await.unwrap());
    assert_eq!(session.bearer().await.unwrap().as_str(), "restored-fresh");
    assert_eq!(
        mcp_probes.load(Ordering::SeqCst),
        0,
        "restore() must use well-known discovery and never probe the MCP endpoint"
    );
    let _ = (refresh_release, refresh_entered);

    // Dedicated quick server issuing a 15-second token on initial code exchange, then
    // blocking on refresh_token so a second concurrent `bearer()` proves lock-free read.
    let entered2 = Arc::new(Notify::new());
    let release2 = Arc::new(Notify::new());
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base2 = format!("http://{}", listener2.local_addr().unwrap());
    let app2 = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let b = base2.clone();
                move || async move {
                    axum::Json(json!({
                        "resource": format!("{b}/mcp"),
                        "authorization_servers": [b],
                        "scopes_supported": ["mcp:read"],
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let b = base2.clone();
                move || async move {
                    axum::Json(json!({
                        "issuer": b,
                        "authorization_endpoint": format!("{b}/authorize"),
                        "token_endpoint": format!("{b}/token"),
                        "code_challenge_methods_supported": ["S256"],
                        "authorization_response_iss_parameter_supported": true,
                    }))
                }
            }),
        )
        .route(
            "/token",
            post({
                let entered = Arc::clone(&entered2);
                let release = Arc::clone(&release2);
                move |Form(form): Form<HashMap<String, String>>| async move {
                    if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
                        entered.notify_waiters();
                        release.notified().await;
                        return axum::Json(json!({
                            "access_token": "refreshed-now",
                            "refresh_token": "rt-2",
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "scope": "mcp:read",
                        }));
                    }
                    // Initial token expires in 15s (within 30s EXPIRY_SKEW, still valid!).
                    axum::Json(json!({
                        "access_token": "soon-expiring",
                        "refresh_token": "rt-1",
                        "token_type": "Bearer",
                        "expires_in": 15,
                        "scope": "mcp:read",
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener2, app2).await.unwrap() });

    let engine_proactive = OAuthClient::new(
        format!("{base2}/mcp"),
        "http://127.0.0.1:9999/cb",
        RegistrationStrategy::preregistered(ClientCredentials::public("c-1"), base2.clone()),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let session_p = Arc::new(OAuthSession::new(
        engine_proactive,
        Arc::new(AutoConsent {
            calls: AtomicUsize::new(0),
        }),
    ));
    assert!(session_p.on_challenge(401, None, None).await.unwrap());

    // Start caller 1: triggers proactive refresh and pauses at `/token`.
    let notified = entered2.notified();
    let s1 = Arc::clone(&session_p);
    let t1 = tokio::spawn(async move { s1.bearer().await });
    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("proactive refresh should start");

    // Caller 2 runs WHILE caller 1's refresh HTTP call is blocked: it waits on
    // the single-flight refresh (not returning the dying token), and both
    // callers observe the single refreshed token.
    let s2 = Arc::clone(&session_p);
    let t2 = tokio::spawn(async move { s2.bearer().await });
    tokio::task::yield_now().await;
    release2.notify_waiters();

    let (r1, r2) = tokio::join!(t1, t2);
    assert_eq!(r1.unwrap().unwrap().as_str(), "refreshed-now");
    assert_eq!(r2.unwrap().unwrap().as_str(), "refreshed-now");
}

struct StaticAssertion(IdentityAssertion);

#[async_trait::async_trait]
impl AssertionSource for StaticAssertion {
    async fn identity_assertion(&self) -> Option<IdentityAssertion> {
        Some(self.0.clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enterprise_session_403_step_up_preserves_previously_granted_scopes() {
    let requested_scopes = Arc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let idp_issuer = format!("{base}/idp");

    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let base = base.clone();
                move || async move {
                    axum::Json(json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [base],
                        "scopes_supported": ["mcp:read"],
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let base = base.clone();
                move || async move {
                    axum::Json(json!({
                        "issuer": base,
                        "token_endpoint": format!("{base}/token"),
                        "grant_types_supported": ["urn:ietf:params:oauth:grant-type:jwt-bearer"],
                        "authorization_grant_profiles_supported": [ID_JAG_PROFILE],
                    }))
                }
            }),
        )
        .route(
            "/idp/token",
            post({
                let requested = Arc::clone(&requested_scopes);
                let base = base.clone();
                let idp_issuer = idp_issuer.clone();
                move |Form(form): Form<HashMap<String, String>>| async move {
                    let scope = form.get("scope").cloned().unwrap_or_default();
                    requested.lock().push(scope.clone());
                    let now = now_secs();
                    let jag = encode_jwt(
                        &json!({ "alg": "RS256", "typ": "oauth-id-jag+jwt" }),
                        &json!({
                            "iss": idp_issuer,
                            "sub": "alice@corp.example",
                            "aud": base,
                            "client_id": "mcp-client",
                            "jti": format!("jag-{}", requested.lock().len()),
                            "iat": now,
                            "exp": now + 300,
                            "resource": format!("{base}/mcp"),
                            "scope": scope,
                        }),
                    );
                    axum::Json(json!({
                        "access_token": jag,
                        "issued_token_type": "urn:ietf:params:oauth:token-type:id-jag",
                        "token_type": "N_A",
                        "scope": scope,
                        "expires_in": 300,
                    }))
                }
            }),
        )
        .route(
            "/token",
            post(|Form(form): Form<HashMap<String, String>>| async move {
                // Echo scopes decoded from the ID-JAG payload.
                let assertion = form.get("assertion").unwrap();
                let payload_b64 = assertion.split('.').nth(1).unwrap();
                let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(payload_b64)
                    .unwrap();
                let claims: Value = serde_json::from_slice(&payload).unwrap();
                let scope = claims["scope"].as_str().unwrap_or("");
                axum::Json(json!({
                    "access_token": format!("tok:{scope}"),
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "scope": scope,
                }))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let idp = IdentityProvider::with_issuer(
        &idp_issuer,
        format!("{base}/idp/token"),
        ClientCredentials::confidential("idp-client", "idp-secret"),
    );
    let engine = EnterpriseAuthorization::new(
        format!("{base}/mcp"),
        &base,
        idp,
        ClientCredentials::confidential("mcp-client", "mcp-secret"),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let session = EnterpriseSession::new(
        engine,
        Arc::new(StaticAssertion(IdentityAssertion::id_token("sso-id-token"))),
    );

    // 1. Initial grant gets default `mcp:read`.
    let tok1 = session.bearer().await.unwrap();
    assert_eq!(tok1.as_str(), "tok:mcp:read");

    // 2. 403 insufficient_scope asking for `mcp:write` MUST preserve `mcp:read`!
    let step_up_hdr = "Bearer error=\"insufficient_scope\", scope=\"mcp:write\"";
    assert!(
        session
            .on_challenge(403, Some(step_up_hdr), Some(tok1.as_str()))
            .await
            .unwrap()
    );
    let tok2 = session.bearer().await.unwrap();
    assert!(
        tok2.as_str().contains("mcp:read") && tok2.as_str().contains("mcp:write"),
        "403 step-up must preserve prior scopes: got {}",
        tok2.as_str()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_session_401_without_resource_metadata_triggers_rediscovery() {
    let discovery_calls = Arc::new(AtomicUsize::new(0));
    let token_calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let calls = Arc::clone(&discovery_calls);
                let base = base.clone();
                move || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [base],
                        "scopes_supported": ["mcp:read"],
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let base = base.clone();
                move || async move {
                    axum::Json(json!({
                        "issuer": base,
                        "token_endpoint": format!("{base}/token"),
                        "grant_types_supported": ["client_credentials"],
                    }))
                }
            }),
        )
        .route(
            "/token",
            post({
                let calls = Arc::clone(&token_calls);
                move || async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    axum::Json(json!({
                        "access_token": format!("m2m-tok-{n}"),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": "mcp:read",
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let engine = MachineAuthorization::new(
        format!("{base}/mcp"),
        &base,
        ClientCredentials::confidential("svc", "secret"),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let session = MachineSession::client_credentials(engine);

    let tok1 = session.bearer().await.unwrap();
    assert_eq!(tok1.as_str(), "m2m-tok-1");
    assert_eq!(discovery_calls.load(Ordering::SeqCst), 1);

    // 401 challenge WITHOUT `resource_metadata` parameter must STILL re-discover!
    assert!(
        session
            .on_challenge(
                401,
                Some("Bearer error=\"invalid_token\""),
                Some("m2m-tok-1")
            )
            .await
            .unwrap()
    );
    assert_eq!(
        discovery_calls.load(Ordering::SeqCst),
        2,
        "MachineSession must re-discover on any 401 challenge even without resource_metadata"
    );
    assert_eq!(session.bearer().await.unwrap().as_str(), "m2m-tok-2");
}

struct MockWorkloadSource {
    jwt: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl WorkloadAssertionSource for MockWorkloadSource {
    fn workload_assertion<'a>(
        &'a self,
        audience: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>> {
        let seen = Arc::clone(&self.seen);
        let aud = audience.to_owned();
        let res = resource.to_owned();
        let jwt = self.jwt.clone();
        Box::pin(async move {
            seen.lock().push((aud, res));
            Ok(Zeroizing::new(jwt))
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workload_session_round_trip_401_rediscovery_and_403_step_up() {
    let discovery_calls = Arc::new(AtomicUsize::new(0));
    let forms = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get({
                let calls = Arc::clone(&discovery_calls);
                let base = base.clone();
                move || async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [base],
                        "scopes_supported": ["mcp:read"],
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get({
                let base = base.clone();
                move || async move {
                    axum::Json(json!({
                        "issuer": base,
                        "token_endpoint": format!("{base}/token"),
                        "grant_types_supported": ["urn:ietf:params:oauth:grant-type:jwt-bearer"],
                    }))
                }
            }),
        )
        .route(
            "/token",
            post({
                let forms = Arc::clone(&forms);
                move |Form(form): Form<HashMap<String, String>>| async move {
                    let scope = form.get("scope").cloned().unwrap_or_default();
                    let n = {
                        let mut f = forms.lock();
                        f.push(form);
                        f.len()
                    };
                    axum::Json(json!({
                        "access_token": format!("wif-{n}:{scope}"),
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": scope,
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let seen_assertions = Arc::new(Mutex::new(Vec::new()));
    let source = Arc::new(MockWorkloadSource {
        jwt: "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ3b3JrbG9hZCJ9.sig".into(),
        seen: Arc::clone(&seen_assertions),
    });

    let engine = WorkloadIdentityAuthorization::new(format!("{base}/mcp"), &base)
        .with_network_policy(NetworkPolicy::default())
        .unwrap();
    let session = WorkloadSession::new(engine, source);

    // 1. Initial bearer exchange.
    let tok1 = session.bearer().await.unwrap();
    assert_eq!(tok1.as_str(), "wif-1:mcp:read");
    assert_eq!(discovery_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        seen_assertions.lock().as_slice(),
        &[(base.clone(), format!("{base}/mcp"))]
    );

    // 2. 403 insufficient_scope step-up preserves `mcp:read` and adds `mcp:write`.
    assert!(
        session
            .on_challenge(
                403,
                Some("Bearer error=\"insufficient_scope\", scope=\"mcp:write\""),
                Some(tok1.as_str()),
            )
            .await
            .unwrap()
    );
    let tok2 = session.bearer().await.unwrap();
    assert!(
        tok2.as_str().contains("mcp:read") && tok2.as_str().contains("mcp:write"),
        "expected stepped-up scopes: {}",
        tok2.as_str()
    );

    // 3. 401 without resource_metadata triggers re-discovery.
    assert!(
        session
            .on_challenge(401, Some("Bearer"), Some(tok2.as_str()))
            .await
            .unwrap()
    );
    assert_eq!(discovery_calls.load(Ordering::SeqCst), 2);
}
