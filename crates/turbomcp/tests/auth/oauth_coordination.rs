//! Public OAuth coordinator concurrency, stale challenges, and refresh rotation.
use axum::{
    Json, Router,
    extract::Form,
    routing::{get, post},
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use turbomcp::{
    auth::client::{
        CallbackParams, ClientCredentials, CredentialStore, CredentialStoreError,
        MemoryCredentialStore, OAuthClient, RegistrationStrategy, StoreResult, TokenSet,
    },
    client::{
        BearerSource,
        oauth::{AuthorizationHandler, OAuthSession},
    },
};

struct Consent {
    calls: AtomicUsize,
}
#[turbomcp::client::async_trait]
impl AuthorizationHandler for Consent {
    async fn authorize(&self, url: &str) -> Result<CallbackParams, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let url = reqwest::Url::parse(url).unwrap();
        let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["code_challenge_method"], "S256");
        assert!(!query["code_challenge"].is_empty());
        tokio::task::yield_now().await;
        Ok(CallbackParams::from_query(&format!(
            "code=granted&state={}",
            query["state"]
        )))
    }
}
struct Fixture {
    session: Arc<OAuthSession>,
    /// The authorization server's issuer, and the protected resource.
    issuer: String,
    resource: String,
    consent: Arc<Consent>,
    grants: Arc<AtomicUsize>,
    refreshes: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
async fn fixture(expiring: bool, reject_refresh: bool) -> Fixture {
    fixture_storing_in(expiring, reject_refresh, None).await
}
async fn fixture_storing_in(
    expiring: bool,
    reject_refresh: bool,
    store: Option<Arc<dyn CredentialStore>>,
) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let resource = format!("{base}/mcp");
    let metadata =
        json!({"resource":resource,"authorization_servers":[base],"scopes_supported":["tools"]});
    let issuer = json!({"issuer":base,"authorization_endpoint":format!("{base}/authorize"),"token_endpoint":format!("{base}/token"),"code_challenge_methods_supported":["S256"]});
    let grants = Arc::new(AtomicUsize::new(0));
    let refreshes = Arc::new(AtomicUsize::new(0));
    let g = grants.clone();
    let r = refreshes.clone();
    let expected_resource = resource.clone();
    let app=Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(move || {let v=metadata.clone(); async move {Json(v)}}))
        .route("/.well-known/oauth-authorization-server", get(move || {let v=issuer.clone(); async move {Json(v)}}))
        .route("/token", post(move |Form(form): Form<HashMap<String,String>>| {
            let g=g.clone(); let r=r.clone(); let resource=expected_resource.clone(); async move {
                assert_eq!(form["resource"], resource);
                let refresh=form["grant_type"]=="refresh_token";
                if refresh { assert_eq!(form["refresh_token"], "refresh-one"); r.fetch_add(1,Ordering::SeqCst); }
                else { assert!(!form["code_verifier"].is_empty()); g.fetch_add(1,Ordering::SeqCst); }
                tokio::task::yield_now().await;
                if refresh && reject_refresh {
                    return (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"})));
                }
                (axum::http::StatusCode::OK, Json(json!({"access_token":if refresh {"access-two"} else {"access-one"},"refresh_token":if refresh {"refresh-two"} else {"refresh-one"},"token_type":"Bearer","expires_in":if expiring && !refresh {1} else {3600},"scope":"tools"})))
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let consent = Arc::new(Consent {
        calls: AtomicUsize::new(0),
    });
    let mut engine = OAuthClient::new(
        resource.clone(),
        "http://localhost/callback",
        RegistrationStrategy::preregistered(ClientCredentials::public("test-client"), base.clone()),
    )
    .with_network_policy(turbomcp::auth::NetworkPolicy::default())
    .expect("the mock authorization server is on loopback");
    if let Some(store) = store {
        engine = engine.with_store(store);
    }
    let session = Arc::new(OAuthSession::new(engine, consent.clone()));
    Fixture {
        session,
        issuer: base,
        resource,
        consent,
        grants,
        refreshes,
        server,
    }
}

#[tokio::test]
async fn simultaneous_challenges_authorize_once_and_stale_rejections_reuse_token() {
    let f = fixture(false, false).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(24));
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let s = f.session.clone();
        let b = barrier.clone();
        jobs.spawn(async move {
            b.wait().await;
            assert!(s.on_challenge(401, None, None).await.unwrap());
        });
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(j) = jobs.join_next().await {
            j.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.grants.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.session.bearer().await.as_deref().map(String::as_str),
        Some("access-one")
    );
    assert!(
        f.session
            .on_challenge(401, None, Some("obsolete"))
            .await
            .unwrap()
    );
    assert!(
        !f.session
            .on_challenge(403, None, Some("access-one"))
            .await
            .unwrap()
    );
    assert!(
        !f.session
            .on_challenge(500, None, Some("access-one"))
            .await
            .unwrap()
    );
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn simultaneous_expiring_token_reads_perform_one_refresh() {
    let f = fixture(true, false).await;
    assert!(f.session.on_challenge(401, None, None).await.unwrap());
    let barrier = Arc::new(tokio::sync::Barrier::new(24));
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let s = f.session.clone();
        let b = barrier.clone();
        jobs.spawn(async move {
            b.wait().await;
            assert_eq!(
                s.bearer().await.as_deref().map(String::as_str),
                Some("access-two")
            );
        });
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(j) = jobs.join_next().await {
            j.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(f.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(f.grants.load(Ordering::SeqCst), 1);
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn rejected_refresh_is_not_retried_by_every_waiting_caller() {
    let f = fixture(true, true).await;
    assert!(f.session.on_challenge(401, None, None).await.unwrap());
    let barrier = Arc::new(tokio::sync::Barrier::new(24));
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..24 {
        let s = f.session.clone();
        let b = barrier.clone();
        jobs.spawn(async move {
            b.wait().await;
            assert_eq!(s.bearer().await, None);
        });
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(j) = jobs.join_next().await {
            j.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(f.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 1);
    // A new protected-resource challenge can start a fresh consent flow.
    assert!(f.session.on_challenge(401, None, None).await.unwrap());
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 2);
}

/// A `401` for the token in hand spends the refresh token before the user:
/// a token whose expiry the server noticed first used to cost a new consent.
#[tokio::test]
async fn a_401_refreshes_before_asking_the_user() {
    let f = fixture(false, false).await;
    assert!(f.session.on_challenge(401, None, None).await.unwrap());
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 1);
    assert!(
        f.session
            .on_challenge(401, None, Some("access-one"))
            .await
            .unwrap()
    );
    assert_eq!(f.refreshes.load(Ordering::SeqCst), 1, "refreshed");
    assert_eq!(
        f.consent.calls.load(Ordering::SeqCst),
        1,
        "the user wasn't asked again"
    );
    assert_eq!(
        f.session.bearer().await.as_deref().map(String::as_str),
        Some("access-two")
    );
}

/// A server that keeps demanding a scope the authorization server won't
/// grant sends the user to authorize at most three times, not once per call.
#[tokio::test]
async fn an_ungrantable_step_up_stops_asking() {
    let f = fixture(false, false).await;
    let challenge = r#"Bearer error="insufficient_scope", scope="admin""#;
    for _ in 0..3 {
        assert!(
            f.session
                .on_challenge(403, Some(challenge), Some("access-one"))
                .await
                .unwrap()
        );
    }
    let refused = f
        .session
        .on_challenge(403, Some(challenge), Some("access-one"))
        .await;
    assert!(
        refused.is_err(),
        "a fourth prompt for the same scopes is refused"
    );
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 3);
}

/// A store whose writes fail while `failing` is set, as a keychain locked
/// after sleep does.
#[derive(Default)]
struct LockedStore {
    inner: MemoryCredentialStore,
    failing: std::sync::atomic::AtomicBool,
}

impl LockedStore {
    fn write(&self) -> StoreResult<()> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(CredentialStoreError::new("the keychain is locked"));
        }
        Ok(())
    }
}

impl CredentialStore for LockedStore {
    fn load_client<'a>(
        &'a self,
        issuer: &'a str,
    ) -> futures::future::BoxFuture<'a, StoreResult<Option<ClientCredentials>>> {
        self.inner.load_client(issuer)
    }
    fn store_client<'a>(
        &'a self,
        issuer: &'a str,
        credentials: &'a ClientCredentials,
    ) -> futures::future::BoxFuture<'a, StoreResult<()>> {
        Box::pin(async move {
            self.write()?;
            self.inner.store_client(issuer, credentials).await
        })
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
        Box::pin(async move {
            self.write()?;
            self.inner.store_tokens(issuer, resource, tokens).await
        })
    }
    fn clear<'a>(&'a self, issuer: &'a str) -> futures::future::BoxFuture<'a, StoreResult<()>> {
        self.inner.clear(issuer)
    }
}

/// Tokens the store can't save are still used, and saved once it can: a
/// rotated refresh token lost to a locked keychain would cost the user
/// their sign-in at the next start.
#[tokio::test]
async fn tokens_the_store_cant_save_are_used_and_saved_later() {
    let store = Arc::new(LockedStore::default());
    store.failing.store(true, Ordering::SeqCst);
    let f = fixture_storing_in(true, false, Some(store.clone())).await;
    assert!(f.session.on_challenge(401, None, None).await.unwrap());
    // Expiring: this refresh rotates to `refresh-two`, still unsaved.
    assert_eq!(
        f.session.bearer().await.as_deref().map(String::as_str),
        Some("access-two")
    );
    let (issuer, resource) = (&f.issuer, &f.resource);
    assert!(
        store
            .inner
            .load_tokens(issuer, resource)
            .await
            .unwrap()
            .is_none()
    );

    store.failing.store(false, Ordering::SeqCst);
    assert_eq!(
        f.session.bearer().await.as_deref().map(String::as_str),
        Some("access-two")
    );
    let saved = store.inner.load_tokens(issuer, resource).await.unwrap();
    assert_eq!(
        saved
            .and_then(|tokens| tokens.refresh_token)
            .as_deref()
            .map(String::as_str),
        Some("refresh-two")
    );
    assert_eq!(f.consent.calls.load(Ordering::SeqCst), 1);
}
