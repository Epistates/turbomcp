//! Enterprise-Managed Authorization (ID-JAG) end to end against a mock IdP
//! and a mock MCP authorization server: discovery and the ID-JAG profile
//! check, RFC 8693 token exchange at the IdP (exact parameters + RFC 10070
//! `aud` + full ID-JAG JWT/claim validation), RFC 7523 JWT bearer grant at
//! the authorization server (including `resource` omission when carried in
//! the ID-JAG and single-use `redeem_id_jag`), 403 step-up scopes, and
//! refusals.

#![cfg(feature = "oauth-client")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use base64::Engine as _;
use serde_json::{Value, json};
use turbomcp_auth::NetworkPolicy;
use turbomcp_auth::client::{
    ClientCredentials, EnterpriseAuthorization, ID_JAG_PROFILE, IdentityAssertion,
    IdentityProvider, OAuthClientError,
};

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
        b64.encode(b"synthetic-signature"),
    )
}

#[derive(Default)]
struct Mock {
    idp_forms: Vec<(HashMap<String, String>, Option<String>)>,
    as_forms: Vec<HashMap<String, String>>,
    /// Leave the ID-JAG profile out of the authorization server's metadata.
    no_profile: bool,
    /// The IdP's policy refuses the exchange.
    idp_denies: bool,
    /// The authorization server lists grant types, the JWT bearer grant not
    /// among them.
    no_jwt_bearer: bool,
    /// Optional custom raw JSON body returned by `/idp/token`.
    idp_response_override: Option<Value>,
    /// Omit `resource` claim from the generated ID-JAG JWT.
    omit_jag_resource: bool,
    /// Optional custom raw JSON body returned by `/token`.
    as_response_override: Option<Value>,
}

type Shared = Arc<Mutex<Mock>>;

async fn spawn(mock: Shared) -> (String, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let idp_issuer = format!("{base}/idp");
    let app = axum::Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route("/.well-known/oauth-authorization-server", get(as_metadata))
        .route("/idp/token", post(idp_token))
        .route("/token", post(as_token))
        .with_state((mock, base.clone(), idp_issuer.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, idp_issuer)
}

async fn resource_metadata(
    State((_, base, _)): State<(Shared, String, String)>,
) -> impl IntoResponse {
    axum::Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "scopes_supported": ["mcp:tools"],
    }))
}

async fn as_metadata(State((mock, base, _)): State<(Shared, String, String)>) -> impl IntoResponse {
    let mut meta = json!({
        "issuer": base,
        "token_endpoint": format!("{base}/token"),
        "grant_types_supported": ["urn:ietf:params:oauth:grant-type:jwt-bearer"],
        "token_endpoint_auth_methods_supported": ["client_secret_post", "private_key_jwt"],
    });
    if !mock.lock().unwrap().no_profile {
        meta["authorization_grant_profiles_supported"] = json!([ID_JAG_PROFILE]);
    }
    if mock.lock().unwrap().no_jwt_bearer {
        meta["grant_types_supported"] = json!(["authorization_code"]);
    }
    axum::Json(meta)
}

fn default_id_jag_claims(
    base: &str,
    idp_issuer: &str,
    scope: Option<&str>,
    include_resource: bool,
) -> Value {
    let now = now_secs();
    let mut claims = json!({
        "iss": idp_issuer,
        "sub": "alice@corp.example",
        "aud": base,
        "client_id": "mcp-client",
        "jti": "jag-1",
        "iat": now,
        "exp": now + 300,
    });
    if include_resource {
        claims["resource"] = json!(format!("{base}/mcp"));
    }
    if let Some(scope) = scope {
        claims["scope"] = json!(scope);
    }
    claims
}

async fn idp_token(
    State((mock, base, idp_issuer)): State<(Shared, String, String)>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let requested_scope = form.get("scope").cloned();
    let mut mock = mock.lock().unwrap();
    mock.idp_forms.push((form, auth));
    if mock.idp_denies {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(
                json!({ "error": "access_denied", "error_description": "not in the MCP group" }),
            ),
        )
            .into_response();
    }
    if let Some(override_body) = mock.idp_response_override.clone() {
        return axum::Json(override_body).into_response();
    }
    let claims = default_id_jag_claims(
        &base,
        &idp_issuer,
        requested_scope.as_deref(),
        !mock.omit_jag_resource,
    );
    let jwt = encode_jwt(
        &json!({ "alg": "ES256", "typ": "oauth-id-jag+jwt" }),
        &claims,
    );
    let mut body = json!({
        "access_token": jwt,
        "issued_token_type": "urn:ietf:params:oauth:token-type:id-jag",
        "token_type": "N_A",
        "expires_in": 300,
    });
    if !mock.omit_jag_resource {
        body["resource"] = json!(format!("{base}/mcp"));
    }
    if let Some(scope) = requested_scope {
        body["scope"] = json!(scope);
    }
    axum::Json(body).into_response()
}

async fn as_token(
    State((mock, _, _)): State<(Shared, String, String)>,
    Form(form): Form<HashMap<String, String>>,
) -> impl IntoResponse {
    let mut mock = mock.lock().unwrap();
    mock.as_forms.push(form);
    if let Some(override_body) = mock.as_response_override.clone() {
        return axum::Json(override_body).into_response();
    }
    axum::Json(json!({
        "access_token": "mcp-access",
        "token_type": "Bearer",
        "expires_in": 3600,
    }))
    .into_response()
}

fn flow(base: &str, idp_issuer: &str) -> EnterpriseAuthorization {
    EnterpriseAuthorization::new(
        format!("{base}/mcp"),
        base,
        IdentityProvider::with_issuer(
            idp_issuer,
            format!("{base}/idp/token"),
            ClientCredentials::confidential("sso-client", "sso-secret"),
        ),
        ClientCredentials::confidential("mcp-client", "mcp-secret"),
    )
    // The mocks live on loopback.
    .with_network_policy(NetworkPolicy::default())
    .unwrap()
}

#[tokio::test]
async fn an_id_token_becomes_an_access_token_through_the_idp() {
    let mock: Shared = Arc::default();
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let tokens = flow(&base, &idp_issuer)
        .authorize(&IdentityAssertion::id_token("the-id-token"), None)
        .await
        .expect("authorized");
    assert_eq!(tokens.access_token.as_str(), "mcp-access");
    assert_eq!(tokens.scopes, ["mcp:tools"]);
    assert!(tokens.expires_at_epoch_secs.is_some());

    let mock = mock.lock().unwrap();
    // RFC 8693 at the IdP, exactly as the extension words it.
    let (form, auth) = &mock.idp_forms[0];
    assert_eq!(
        form["grant_type"],
        "urn:ietf:params:oauth:grant-type:token-exchange"
    );
    assert_eq!(
        form["requested_token_type"],
        "urn:ietf:params:oauth:token-type:id-jag"
    );
    assert_eq!(form["audience"], base, "the authorization server's issuer");
    assert_eq!(form["resource"], format!("{base}/mcp"));
    assert_eq!(form["subject_token"], "the-id-token");
    assert_eq!(
        form["subject_token_type"],
        "urn:ietf:params:oauth:token-type:id_token"
    );
    assert_eq!(form["scope"], "mcp:tools");
    assert!(
        auth.as_deref().is_some_and(|a| a.starts_with("Basic ")),
        "the SSO client authenticates at the IdP"
    );
    // RFC 7523 at the MCP authorization server: `resource` is omitted because
    // the signed ID-JAG already carries it.
    let form = &mock.as_forms[0];
    assert_eq!(
        form["grant_type"],
        "urn:ietf:params:oauth:grant-type:jwt-bearer"
    );
    assert!(form["assertion"].split('.').count() == 3);
    assert!(
        !form.contains_key("resource"),
        "duplicate resource omitted when ID-JAG carries it"
    );
    assert_eq!(form["client_id"], "mcp-client");
    assert_eq!(form["client_secret"], "mcp-secret");
}

#[tokio::test]
async fn resource_is_included_on_jwt_bearer_when_id_jag_omits_it() {
    let mock: Shared = Arc::default();
    mock.lock().unwrap().omit_jag_resource = true;
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let engine = flow(&base, &idp_issuer);
    let discovered = engine.discover(None).await.unwrap();
    let id_jag = engine
        .request_id_jag(
            &discovered,
            &IdentityAssertion::id_token("the-id-token"),
            &["mcp:tools".into()],
        )
        .await
        .unwrap();
    assert!(!id_jag.carries_resource());
    assert!(!id_jag.is_expired());
    assert!(id_jag.expires_at() > now_secs());

    // Consume by value through `IdJag::redeem_id_jag`.
    let tokens = id_jag.redeem_id_jag(&engine, &discovered).await.unwrap();
    assert_eq!(tokens.access_token.as_str(), "mcp-access");
    let form = &mock.lock().unwrap().as_forms[0];
    assert_eq!(form["resource"], format!("{base}/mcp"));
}

/// Both token endpoints can use RFC 7523 / RFC 10070: when `IdentityProvider::with_issuer`
/// is used, the IdP `private_key_jwt` `aud` is the IdP issuer (not token_endpoint).
#[cfg(feature = "jwt")]
#[tokio::test]
async fn private_key_jwt_uses_idp_issuer_as_rfc10070_audience() {
    use jsonwebtoken::{Algorithm, DecodingKey, Validation};
    use turbomcp_auth::client::ClientAssertion;

    let mock: Shared = Arc::default();
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let key = b"enterprise-private-key-jwt-key-32!";
    let assertion = || {
        ClientAssertion::new(
            turbomcp_auth::SigningKey::from_secret(key).expect("a non-empty HMAC key"),
            turbomcp_auth::Algorithm::HS256,
        )
        .with_key_id("enterprise-key")
        .with_explicit_type()
    };
    let idp = IdentityProvider::with_issuer(
        &idp_issuer,
        format!("{base}/idp/token"),
        ClientCredentials::confidential("sso-client", "sso-secret"),
    )
    .with_private_key_jwt(assertion());
    let flow = EnterpriseAuthorization::new(
        format!("{base}/mcp"),
        &base,
        idp,
        ClientCredentials::confidential("mcp-client", "mcp-secret"),
    )
    .with_private_key_jwt(assertion())
    .with_network_policy(NetworkPolicy::default())
    .unwrap();

    flow.authorize(&IdentityAssertion::id_token("the-id-token"), None)
        .await
        .expect("both token endpoints accept the signed assertions");

    let mock = mock.lock().unwrap();
    let (idp_form, idp_auth) = &mock.idp_forms[0];
    assert!(idp_auth.is_none(), "no Basic credentials");
    assert!(!idp_form.contains_key("client_secret"));
    assert_eq!(
        idp_form["client_assertion_type"],
        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
    );
    let mut idp_val = Validation::new(Algorithm::HS256);
    idp_val.set_audience(&[idp_issuer.as_str()]);
    idp_val.set_issuer(&["sso-client"]);
    let idp_token = jsonwebtoken::decode::<Value>(
        &idp_form["client_assertion"],
        &DecodingKey::from_secret(key).unwrap(),
        &idp_val,
    )
    .expect("IdP assertion aud must be the IdP issuer per RFC 10070");
    assert_eq!(
        idp_token.header.typ.as_deref(),
        Some("client-authentication+jwt")
    );

    let as_form = &mock.as_forms[0];
    let mut as_val = Validation::new(Algorithm::HS256);
    as_val.set_audience(&[base.as_str()]);
    as_val.set_issuer(&["mcp-client"]);
    jsonwebtoken::decode::<Value>(
        &as_form["client_assertion"],
        &DecodingKey::from_secret(key).unwrap(),
        &as_val,
    )
    .expect("MCP AS assertion aud must be the AS issuer per RFC 10070");
}

#[tokio::test]
async fn idp_issuer_equal_to_as_issuer_is_rejected() {
    let mock: Shared = Arc::default();
    let (base, _) = spawn(Arc::clone(&mock)).await;
    let same = EnterpriseAuthorization::new(
        format!("{base}/mcp"),
        &base,
        IdentityProvider::with_issuer(
            &base,
            format!("{base}/idp/token"),
            ClientCredentials::confidential("sso-client", "sso-secret"),
        ),
        ClientCredentials::confidential("mcp-client", "mcp-secret"),
    )
    .with_network_policy(NetworkPolicy::default())
    .unwrap();
    let err = same
        .authorize(&IdentityAssertion::id_token("the-id-token"), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, OAuthClientError::Discovery(m) if m.contains("must differ")),
        "{err}"
    );
    assert!(mock.lock().unwrap().idp_forms.is_empty());
}

#[tokio::test]
async fn id_jag_validation_rejects_malformed_and_mismatched_responses() {
    let mock: Shared = Arc::default();
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let engine = flow(&base, &idp_issuer);
    let discovered = engine.discover(None).await.unwrap();
    let scopes = vec!["mcp:tools".to_owned()];

    let valid_header = || json!({ "alg": "ES256", "typ": "oauth-id-jag+jwt" });
    let valid_claims = || default_id_jag_claims(&base, &idp_issuer, Some("mcp:tools"), true);
    let wrap = |jwt: String, extra: Value| {
        let mut body = json!({
            "access_token": jwt,
            "issued_token_type": "urn:ietf:params:oauth:token-type:id-jag",
            "token_type": "N_A",
            "resource": format!("{base}/mcp"),
            "scope": "mcp:tools",
        });
        for (k, v) in extra.as_object().unwrap() {
            if v.is_null() {
                body.as_object_mut().unwrap().remove(k);
            } else {
                body[k] = v.clone();
            }
        }
        body
    };

    let cases: Vec<(&str, Value)> = vec![
        ("opaque non-jwt", wrap("opaque-token".into(), json!({}))),
        (
            "wrong token_type",
            wrap(
                encode_jwt(&valid_header(), &valid_claims()),
                json!({ "token_type": "Bearer" }),
            ),
        ),
        (
            "unexpected refresh_token",
            wrap(
                encode_jwt(&valid_header(), &valid_claims()),
                json!({ "refresh_token": "rt-1" }),
            ),
        ),
        (
            "alg none",
            wrap(
                encode_jwt(
                    &json!({ "alg": "none", "typ": "oauth-id-jag+jwt" }),
                    &valid_claims(),
                ),
                json!({}),
            ),
        ),
        (
            "wrong typ",
            wrap(
                encode_jwt(&json!({ "alg": "ES256", "typ": "JWT" }), &valid_claims()),
                json!({}),
            ),
        ),
        ("wrong iss", {
            let mut c = valid_claims();
            c["iss"] = json!("https://other-idp.example");
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("wrong aud", {
            let mut c = valid_claims();
            c["aud"] = json!("https://other-as.example");
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("wrong client_id", {
            let mut c = valid_claims();
            c["client_id"] = json!("other-client");
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("empty sub", {
            let mut c = valid_claims();
            c["sub"] = json!("   ");
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("empty jti", {
            let mut c = valid_claims();
            c["jti"] = json!("");
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("expired exp", {
            let mut c = valid_claims();
            c["exp"] = json!(now_secs() - 10);
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("future iat", {
            let mut c = valid_claims();
            c["iat"] = json!(now_secs() + 600);
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("wrong resource in claims", {
            let mut c = valid_claims();
            c["resource"] = json!("https://evil.example/mcp");
            wrap(encode_jwt(&valid_header(), &c), json!({}))
        }),
        ("scope escalation", {
            let mut c = valid_claims();
            c["scope"] = json!("mcp:tools admin:all");
            wrap(
                encode_jwt(&valid_header(), &c),
                json!({ "scope": "mcp:tools admin:all" }),
            )
        }),
        (
            "response scope mismatch",
            wrap(
                encode_jwt(&valid_header(), &valid_claims()),
                json!({ "scope": "other" }),
            ),
        ),
        (
            "authorization_details rejected",
            wrap(
                encode_jwt(&valid_header(), &valid_claims()),
                json!({ "authorization_details": [{"type": "custom"}] }),
            ),
        ),
    ];

    for (name, body) in cases {
        mock.lock().unwrap().idp_response_override = Some(body);
        let err = engine
            .request_id_jag(
                &discovered,
                &IdentityAssertion::id_token("the-id-token"),
                &scopes,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, OAuthClientError::TokenExchange(_)),
            "{name}: expected TokenExchange, got {err:?}"
        );
    }
    assert!(
        mock.lock().unwrap().as_forms.is_empty(),
        "no invalid ID-JAG should ever reach the resource AS"
    );
}

#[tokio::test]
async fn resource_as_unexpected_refresh_token_and_zero_lifetime_are_rejected() {
    let mock: Shared = Arc::default();
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let engine = flow(&base, &idp_issuer);

    for (name, body) in [
        (
            "refresh_token",
            json!({
                "access_token": "mcp-access",
                "token_type": "Bearer",
                "refresh_token": "rt-unexpected",
                "expires_in": 3600,
            }),
        ),
        (
            "zero expires_in",
            json!({
                "access_token": "mcp-access",
                "token_type": "Bearer",
                "expires_in": 0,
            }),
        ),
    ] {
        mock.lock().unwrap().as_response_override = Some(body);
        let err = engine
            .authorize(&IdentityAssertion::id_token("the-id-token"), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, OAuthClientError::TokenExchange(_)),
            "{name}: expected TokenExchange, got {err:?}"
        );
    }
}

#[tokio::test]
async fn authorize_with_scopes_preserves_step_up_scopes() {
    let mock: Shared = Arc::default();
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let engine = flow(&base, &idp_issuer);
    let step_up = vec!["mcp:tools".to_owned(), "files:write".to_owned()];
    let tokens = engine
        .authorize_with_scopes(&IdentityAssertion::id_token("the-id-token"), None, &step_up)
        .await
        .expect("step-up authorized");
    assert_eq!(tokens.scopes, step_up);
    let (idp_form, _) = &mock.lock().unwrap().idp_forms[0];
    assert_eq!(idp_form["scope"], "mcp:tools files:write");
}

#[tokio::test]
async fn wrong_discovered_issuer_is_rejected_in_request_and_exchange() {
    let mock: Shared = Arc::default();
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let other_mock: Shared = Arc::default();
    let (other_base, _) = spawn(Arc::clone(&other_mock)).await;

    let engine = flow(&base, &idp_issuer);
    let other_engine = flow(&other_base, &idp_issuer);
    let other_discovered = other_engine.discover(None).await.unwrap();

    let err = engine
        .request_id_jag(
            &other_discovered,
            &IdentityAssertion::id_token("the-id-token"),
            &["mcp:tools".into()],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, OAuthClientError::IssuerChanged { .. }),
        "{err}"
    );

    let discovered = engine.discover(None).await.unwrap();
    let id_jag = engine
        .request_id_jag(
            &discovered,
            &IdentityAssertion::id_token("the-id-token"),
            &["mcp:tools".into()],
        )
        .await
        .unwrap();
    let err = engine
        .redeem_id_jag(&other_discovered, id_jag)
        .await
        .unwrap_err();
    assert!(
        matches!(err, OAuthClientError::IssuerChanged { .. }),
        "{err}"
    );
}

#[tokio::test]
async fn a_server_without_the_profile_is_refused_before_anything_is_sent() {
    let mock: Shared = Arc::default();
    mock.lock().unwrap().no_profile = true;
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let err = flow(&base, &idp_issuer)
        .authorize(&IdentityAssertion::id_token("t"), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, OAuthClientError::Discovery(m) if m.contains("ID-JAG")),
        "{err}"
    );
    assert!(
        mock.lock().unwrap().idp_forms.is_empty(),
        "the IdP was never asked"
    );
}

#[tokio::test]
async fn the_idps_refusal_is_reported() {
    let mock: Shared = Arc::default();
    mock.lock().unwrap().idp_denies = true;
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let err = flow(&base, &idp_issuer)
        .authorize(&IdentityAssertion::id_token("t"), None)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, OAuthClientError::TokenRejected { error, description } if error == "access_denied" && description.as_deref().is_some_and(|d| d.contains("not in the MCP group"))),
        "{err}"
    );
    assert!(mock.lock().unwrap().as_forms.is_empty());
}

#[test]
fn assertions_and_urls_never_leak_in_debug() {
    let assertion = IdentityAssertion::id_token("secret-id-token");
    assert!(!format!("{assertion:?}").contains("secret"));

    let idp = IdentityProvider::with_issuer(
        "https://idp.example?iss_secret=1",
        "https://idp.example/token?tok_secret=2",
        ClientCredentials::confidential("sso-client", "sso-secret"),
    );
    let dbg = format!("{idp:?}");
    assert!(!dbg.contains("iss_secret"), "{dbg}");
    assert!(!dbg.contains("tok_secret"), "{dbg}");
    assert!(!dbg.contains("sso-secret"), "{dbg}");
}

/// An authorization server that lists its grant types without the JWT bearer
/// grant can't take an ID-JAG, so the flow stops before it asks the identity
/// provider for one.
#[tokio::test]
async fn an_authorization_server_without_the_jwt_bearer_grant_is_refused_before_the_idp() {
    let mock: Shared = Arc::default();
    mock.lock().unwrap().no_jwt_bearer = true;
    let (base, idp_issuer) = spawn(Arc::clone(&mock)).await;
    let refused = flow(&base, &idp_issuer)
        .authorize(&IdentityAssertion::id_token("the-id-token"), None)
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(
        mock.lock().unwrap().idp_forms.is_empty(),
        "the identity provider was asked for an ID-JAG nobody can use"
    );
}
