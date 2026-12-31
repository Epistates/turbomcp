//! Workload Identity Federation (WIF, SEP-1933 / RFC 7523 §2.1 `jwt-bearer`)
//! end-to-end tests: discovery, issuer pinning, `WorkloadAssertionSource`,
//! assertion-only and registered-client authentication, RFC 8707 `resource`,
//! step-up scopes, and refusals.

#![cfg(feature = "oauth-client")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use futures::future::BoxFuture;
use serde_json::json;
use turbomcp_auth::client::{
    ClientAssertionSigner, ClientCredentials, OAuthClientError, WorkloadAssertionSource,
    WorkloadIdentityAuthorization, workload::JWT_BEARER_GRANT,
};
use turbomcp_auth::{NetworkPolicy, Zeroizing};

#[derive(Default)]
struct Mock {
    forms: Vec<(HashMap<String, String>, Option<String>)>,
    grants: Option<Vec<&'static str>>,
}

type Shared = Arc<Mutex<Mock>>;

async fn spawn(mock: Shared) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route("/.well-known/oauth-authorization-server", get(as_metadata))
        .route("/token", post(token))
        .with_state((mock, base.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn resource_metadata(State((_, base)): State<(Shared, String)>) -> impl IntoResponse {
    axum::Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "scopes_supported": ["mcp:tools"],
    }))
}

async fn as_metadata(State((mock, base)): State<(Shared, String)>) -> impl IntoResponse {
    let mut meta = json!({
        "issuer": base,
        "token_endpoint": format!("{base}/token"),
    });
    if let Some(grants) = &mock.lock().unwrap().grants {
        meta["grant_types_supported"] = json!(grants);
    }
    axum::Json(meta)
}

async fn token(
    State((mock, _)): State<(Shared, String)>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    mock.lock().unwrap().forms.push((form, auth));
    axum::Json(json!({
        "access_token": "wif-access-token",
        "token_type": "Bearer",
        "expires_in": 900,
    }))
}

struct MockWorkloadSource {
    token: String,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl WorkloadAssertionSource for MockWorkloadSource {
    fn workload_assertion<'a>(
        &'a self,
        audience: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>> {
        let seen = Arc::clone(&self.seen);
        let audience = audience.to_owned();
        let resource = resource.to_owned();
        let token = self.token.clone();
        Box::pin(async move {
            seen.lock().unwrap().push((audience, resource));
            Ok(Zeroizing::new(token))
        })
    }
}

#[tokio::test]
async fn workload_assertion_exchanges_directly_without_client_credentials() {
    let mock: Shared = Arc::default();
    let base = spawn(Arc::clone(&mock)).await;
    let seen = Arc::default();
    let source = MockWorkloadSource {
        token: "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJrczphcHAifQ.sig".into(),
        seen: Arc::clone(&seen),
    };

    let wif = WorkloadIdentityAuthorization::new(format!("{base}/mcp"), &base)
        .with_network_policy(NetworkPolicy::default())
        .unwrap();
    let tokens = wif.authorize(&source, None).await.expect("authorized");
    assert_eq!(tokens.access_token.as_str(), "wif-access-token");
    assert_eq!(tokens.scopes, ["mcp:tools"]);
    assert!(tokens.expires_at_epoch_secs.is_some());

    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &[(base.clone(), format!("{base}/mcp"))]
    );
    let (form, auth) = &mock.lock().unwrap().forms[0];
    assert!(auth.is_none());
    assert!(!form.contains_key("client_id"));
    assert_eq!(form["grant_type"], JWT_BEARER_GRANT);
    assert_eq!(
        form["assertion"],
        "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJrczphcHAifQ.sig"
    );
    assert_eq!(form["resource"], format!("{base}/mcp"));
    assert_eq!(form["scope"], "mcp:tools");
}

#[tokio::test]
async fn workload_supports_registered_client_auth_and_external_signer() {
    struct StaticSigner;
    impl ClientAssertionSigner for StaticSigner {
        fn sign_assertion<'a>(
            &'a self,
            client_id: &'a str,
            audience: &'a str,
        ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>> {
            let jwt = format!("hdr.{client_id}.{audience}");
            Box::pin(async move { Ok(Zeroizing::new(jwt)) })
        }
    }

    let mock: Shared = Arc::default();
    let base = spawn(Arc::clone(&mock)).await;
    let source = MockWorkloadSource {
        token: "workload.jwt.assertion".into(),
        seen: Arc::default(),
    };

    let wif = WorkloadIdentityAuthorization::new(format!("{base}/mcp"), &base)
        .with_credentials(ClientCredentials::public("wif-client"))
        .with_client_assertion_signer(Arc::new(StaticSigner))
        .with_include_resource(false)
        .with_network_policy(NetworkPolicy::default())
        .unwrap();

    let step_up = vec!["mcp:tools".to_owned(), "data:read".to_owned()];
    let tokens = wif
        .authorize_with_scopes(&source, None, &step_up)
        .await
        .expect("authorized with signer");
    assert_eq!(tokens.scopes, step_up);

    let (form, _) = &mock.lock().unwrap().forms[0];
    assert_eq!(form["grant_type"], JWT_BEARER_GRANT);
    assert_eq!(form["assertion"], "workload.jwt.assertion");
    assert_eq!(form["client_id"], "wif-client");
    assert_eq!(
        form["client_assertion_type"],
        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
    );
    assert_eq!(form["client_assertion"], format!("hdr.wif-client.{base}"));
    assert!(!form.contains_key("resource"));
    assert_eq!(form["scope"], "mcp:tools data:read");
}

#[tokio::test]
async fn workload_enforces_issuer_pinning_grant_support_and_non_empty_assertion() {
    let mock: Shared = Arc::default();
    let base = spawn(Arc::clone(&mock)).await;

    // Wrong issuer rejected at discover().
    let pinned_elsewhere =
        WorkloadIdentityAuthorization::new(format!("{base}/mcp"), "https://other.example")
            .with_network_policy(NetworkPolicy::default())
            .unwrap();
    assert!(matches!(
        pinned_elsewhere.discover(None).await,
        Err(OAuthClientError::IssuerChanged { .. })
    ));

    // Wrong issuer rejected at exchange_assertion() even with a foreign Discovered.
    let valid = WorkloadIdentityAuthorization::new(format!("{base}/mcp"), &base)
        .with_network_policy(NetworkPolicy::default())
        .unwrap();
    let discovered = valid.discover(None).await.unwrap();
    assert!(matches!(
        pinned_elsewhere
            .exchange_assertion(&discovered, &Zeroizing::new("jwt".into()), &[])
            .await,
        Err(OAuthClientError::IssuerChanged { .. })
    ));

    // Empty assertion rejected before sending HTTP.
    assert!(matches!(
        valid
            .exchange_assertion(&discovered, &Zeroizing::new("   ".into()), &[])
            .await,
        Err(OAuthClientError::TokenExchange(_))
    ));
    assert!(mock.lock().unwrap().forms.is_empty());

    // AS advertising grant_types_supported without jwt-bearer is rejected.
    mock.lock().unwrap().grants = Some(vec!["client_credentials"]);
    let discovered_no_jwt = valid.discover(None).await.unwrap();
    assert!(matches!(
        valid
            .exchange_assertion(&discovered_no_jwt, &Zeroizing::new("jwt".into()), &[])
            .await,
        Err(OAuthClientError::Discovery(_))
    ));
    assert!(mock.lock().unwrap().forms.is_empty());

    // Default NetworkPolicy::public_only refuses loopback.
    let strict = WorkloadIdentityAuthorization::new(format!("{base}/mcp"), &base);
    assert!(strict.discover(None).await.is_err());
}
