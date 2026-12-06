//! Resource-server validation end-to-end: sign a token, validate it through a
//! `ResourceServer`, and assert the spec's accept/reject behavior — audience
//! binding, issuer, expiry, signature, scope, and the `WWW-Authenticate`
//! challenges.
//!
//! Tokens are HS256 over a symmetric (`oct`) JWK: the validation path
//! (header `kid` → JWK lookup → `decode` with `aud`/`iss`/`exp`/leeway) is
//! identical to RS256, without needing RSA keygen in-test.

#![cfg(feature = "jwt")]

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use turbomcp_auth::{JwtValidator, ResourceMetadata, ResourceServer, StaticJwks};
use turbomcp_service::{AuthDecision, HttpAuthenticator};

const SECRET: &[u8] = b"test-hmac-secret-key-thirty-two!";
const KID: &str = "test-1";
const RESOURCE: &str = "https://mcp.example.com";
const ISSUER: &str = "https://auth.example.com";
const METADATA_URL: &str = "https://mcp.example.com/.well-known/oauth-protected-resource";

fn jwks_json() -> String {
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": KID } ]}).to_string()
}

/// A `ResourceServer` over the test JWKS, requiring `mcp:use`.
fn resource_server() -> ResourceServer<JwtValidator<StaticJwks>> {
    let jwks = StaticJwks::from_json(&jwks_json()).expect("valid jwks");
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let metadata = ResourceMetadata::new(RESOURCE, [ISSUER]).with_scopes_supported(["mcp:use"]);
    ResourceServer::new(validator, metadata, METADATA_URL).with_required_scopes(["mcp:use"])
}

/// Far-future expiry so valid tokens stay valid.
fn future_exp() -> i64 {
    4_102_444_800 // 2100-01-01
}

fn sign(claims: Value) -> String {
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.to_owned());
    encode(
        &header,
        &claims,
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .expect("sign")
}

fn good_claims() -> Value {
    json!({
        "sub": "user-42",
        "aud": RESOURCE,
        "iss": ISSUER,
        "exp": future_exp(),
        "scope": "mcp:use files:read",
    })
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn valid_token_is_allowed_with_identity() {
    let rs = resource_server();
    let token = sign(good_claims());
    let decision = rs.authenticate(Some(&bearer(&token))).await;
    match decision {
        AuthDecision::Allow(principal) => {
            assert_eq!(principal.subject(), Some("user-42"));
            assert_eq!(principal.claim("iss"), Some(&json!(ISSUER)));
            assert_eq!(principal.claim("aud"), Some(&json!(RESOURCE)));
        }
        other => panic!("expected Allow, got {other:?}"),
    }
}

#[tokio::test]
async fn missing_header_is_bare_401() {
    let rs = resource_server();
    let AuthDecision::Challenge {
        status,
        www_authenticate,
        ..
    } = rs.authenticate(None).await
    else {
        panic!("expected challenge");
    };
    assert_eq!(status, 401);
    // No token presented → no `error=`, but the metadata pointer is there.
    assert!(!www_authenticate.contains("error="));
    assert!(www_authenticate.contains(&format!("resource_metadata=\"{METADATA_URL}\"")));
    assert!(www_authenticate.contains("scope=\"mcp:use\""));
}

#[tokio::test]
async fn wrong_audience_is_401_invalid_token() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims["aud"] = json!("https://other.example.com");
    let AuthDecision::Challenge {
        status,
        www_authenticate,
        ..
    } = rs.authenticate(Some(&bearer(&sign(claims)))).await
    else {
        panic!("expected challenge");
    };
    assert_eq!(status, 401);
    assert!(www_authenticate.contains("error=\"invalid_token\""));
}

#[tokio::test]
async fn wrong_issuer_is_rejected() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims["iss"] = json!("https://evil.example.com");
    assert!(matches!(
        rs.authenticate(Some(&bearer(&sign(claims)))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

#[tokio::test]
async fn expired_token_is_rejected() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims["exp"] = json!(1_000_000_000); // 2001
    assert!(matches!(
        rs.authenticate(Some(&bearer(&sign(claims)))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

#[tokio::test]
async fn bad_signature_is_rejected() {
    let rs = resource_server();
    let token = sign(good_claims());
    // Tamper with the payload segment.
    let mut parts: Vec<&str> = token.split('.').collect();
    parts[2] = "AAAAtampered_signatureAAAA";
    let tampered = parts.join(".");
    assert!(matches!(
        rs.authenticate(Some(&bearer(&tampered))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

#[tokio::test]
async fn insufficient_scope_is_403() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims["scope"] = json!("files:read"); // lacks mcp:use
    let AuthDecision::Challenge {
        status,
        www_authenticate,
        ..
    } = rs.authenticate(Some(&bearer(&sign(claims)))).await
    else {
        panic!("expected challenge");
    };
    assert_eq!(status, 403);
    assert!(www_authenticate.contains("error=\"insufficient_scope\""));
    assert!(www_authenticate.contains("scope=\"mcp:use\""));
}

/// The classic JWT algorithm-confusion bypass: the validator's alg allowlist
/// (default `[RS256]`) must reject an HS256 token even though it is "validly"
/// signed with a key the source can resolve — the allowlist fires first.
#[tokio::test]
async fn algorithm_outside_the_allowlist_is_rejected() {
    let jwks = StaticJwks::from_json(&jwks_json()).expect("valid jwks");
    // Default allowlist: RS256 only. The presented token is HS256.
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER);
    let metadata = ResourceMetadata::new(RESOURCE, [ISSUER]);
    let rs = ResourceServer::new(validator, metadata, METADATA_URL);
    let AuthDecision::Challenge {
        status,
        www_authenticate,
        ..
    } = rs.authenticate(Some(&bearer(&sign(good_claims())))).await
    else {
        panic!("HS256 must not pass an RS256-only validator");
    };
    assert_eq!(status, 401);
    assert!(www_authenticate.contains("error=\"invalid_token\""));
}

/// An unsigned token (`alg: "none"`) is rejected at the header parse.
#[tokio::test]
async fn alg_none_token_is_rejected() {
    let rs = resource_server();
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(good_claims().to_string().as_bytes());
    let unsigned = format!("{header}.{payload}.");
    assert!(matches!(
        rs.authenticate(Some(&bearer(&unsigned))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

/// A token missing any of the required spec claims (`exp`, `aud`, `iss`) is
/// rejected even with a valid signature — absence must not mean "unchecked".
#[tokio::test]
async fn missing_required_claims_are_rejected() {
    let rs = resource_server();
    for claim in ["exp", "aud", "iss"] {
        let mut claims = good_claims();
        claims.as_object_mut().unwrap().remove(claim);
        assert!(
            matches!(
                rs.authenticate(Some(&bearer(&sign(claims)))).await,
                AuthDecision::Challenge { status: 401, .. }
            ),
            "a token without `{claim}` must be rejected"
        );
    }
}

/// `sub` is required to form a principal.
#[tokio::test]
async fn missing_sub_is_rejected() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims.as_object_mut().unwrap().remove("sub");
    assert!(matches!(
        rs.authenticate(Some(&bearer(&sign(claims)))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

/// An empty `sub` names nobody: accepted, every token carrying one would be
/// the same principal (sessions, tasks, quotas and pooled upstreams all key
/// on issuer and subject).
#[tokio::test]
async fn an_empty_sub_is_rejected() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims["sub"] = json!("");
    assert!(matches!(
        rs.authenticate(Some(&bearer(&sign(claims)))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

/// `kid` resolution: an unknown `kid` is a 401, and a `kid`-less token against
/// a multi-key set is ambiguous and rejected rather than guessed.
#[tokio::test]
async fn kid_resolution_failures_are_rejected() {
    // Unknown kid against the single-key set.
    let rs = resource_server();
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("no-such-kid".to_owned());
    let token = encode(
        &header,
        &good_claims(),
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap();
    assert!(matches!(
        rs.authenticate(Some(&bearer(&token))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));

    // kid-less token against a two-key set: ambiguous → rejected.
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let two = json!({ "keys": [
        { "kty": "oct", "k": k, "alg": "HS256", "kid": "a" },
        { "kty": "oct", "k": k, "alg": "HS256", "kid": "b" },
    ]})
    .to_string();
    let jwks = StaticJwks::from_json(&two).expect("valid jwks");
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    let metadata = ResourceMetadata::new(RESOURCE, [ISSUER]);
    let rs = ResourceServer::new(validator, metadata, METADATA_URL);
    let kidless = encode(
        &Header::new(Algorithm::HS256),
        &good_claims(),
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap();
    assert!(matches!(
        rs.authenticate(Some(&bearer(&kidless))).await,
        AuthDecision::Challenge { status: 401, .. }
    ));
}

/// Scopes also come from the `scp` array claim (the second OAuth shape).
#[tokio::test]
async fn scp_array_scopes_are_extracted() {
    let rs = resource_server();
    let mut claims = good_claims();
    claims.as_object_mut().unwrap().remove("scope");
    claims["scp"] = json!(["mcp:use", "files:read"]);
    match rs.authenticate(Some(&bearer(&sign(claims)))).await {
        AuthDecision::Allow(principal) => {
            assert_eq!(principal.subject(), Some("user-42"));
        }
        other => panic!("scp-array scopes must satisfy required_scopes, got {other:?}"),
    }
}

#[test]
fn resource_metadata_document_shape() {
    let rs = resource_server();
    let doc = rs.resource_metadata();
    assert_eq!(doc["resource"], RESOURCE);
    assert_eq!(doc["authorization_servers"][0], ISSUER);
    assert_eq!(doc["scopes_supported"][0], "mcp:use");
    assert_eq!(doc["bearer_methods_supported"][0], "header");
}

/// A key whose JWK names another algorithm doesn't verify this token's
/// (RFC 7517 §4.4).
#[tokio::test]
async fn a_key_published_for_another_algorithm_verifies_nothing() {
    use turbomcp_auth::BearerValidator;
    let k = URL_SAFE_NO_PAD.encode(SECRET);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS384", "kid": KID } ]}).to_string(),
    )
    .unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER)
        .with_algorithms(vec![turbomcp_auth::Algorithm::HS256]);
    assert!(validator.validate(&sign(good_claims())).await.is_err());
}

/// With `require_access_token_type`, only a token typed `at+jwt` (RFC 9068)
/// is accepted: an ID token from the same issuer can't stand in for one.
#[tokio::test]
async fn an_untyped_token_is_refused_when_access_tokens_must_be_typed() {
    use turbomcp_auth::BearerValidator;
    let validator = JwtValidator::new(
        StaticJwks::from_json(&jwks_json()).unwrap(),
        RESOURCE,
        ISSUER,
    )
    .with_algorithms(vec![turbomcp_auth::Algorithm::HS256])
    .with_access_token_type_required();
    assert!(
        validator.validate(&sign(good_claims())).await.is_err(),
        "typ JWT"
    );

    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.to_owned());
    header.typ = Some("at+jwt".to_owned());
    let typed = encode(
        &header,
        &good_claims(),
        &EncodingKey::from_secret(SECRET).expect("a non-empty HMAC key"),
    )
    .unwrap();
    validator
        .validate(&typed)
        .await
        .expect("typed as an access token");
}

/// A resource server whose metadata names a resource its validator won't
/// accept tokens for is refused at construction: every client token would
/// be.
#[test]
#[should_panic(expected = "is not an audience the validator accepts")]
fn a_resource_the_validator_rejects_is_a_construction_error() {
    let jwks = StaticJwks::from_json(&jwks_json()).unwrap();
    let validator = JwtValidator::new(jwks, "https://mcp.example.com/mcp", ISSUER);
    let _ = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, [ISSUER]),
        METADATA_URL,
    );
}

/// Protected resource metadata "MUST include the `authorization_servers`
/// field containing at least one authorization server": without one a
/// client has nowhere to get a token, so it's refused at construction.
#[test]
#[should_panic(expected = "names no authorization server")]
fn metadata_without_an_authorization_server_is_a_construction_error() {
    let jwks = StaticJwks::from_json(&jwks_json()).unwrap();
    let validator = JwtValidator::new(jwks, RESOURCE, ISSUER);
    let _ = ResourceServer::new(
        validator,
        ResourceMetadata::new(RESOURCE, Vec::<String>::new()),
        METADATA_URL,
    );
}

/// A token that can't be one (whitespace or a control character inside it) is
/// refused before it reaches the validator, as an invalid token: MCP says
/// "Invalid or expired tokens MUST receive a HTTP 401 response", and RFC 6750
/// names a malformed token `invalid_token`. A `401` is what sends a client
/// back for a new token; a `400` doesn't.
#[tokio::test]
async fn a_token_with_whitespace_inside_is_an_invalid_token() {
    let rs = resource_server();
    for header in ["Bearer abc def", "Bearer abc\u{1}def", "Bearer abc\tdef"] {
        match rs.authenticate(Some(header)).await {
            AuthDecision::Challenge {
                status,
                www_authenticate,
                ..
            } => {
                assert_eq!(status, 401, "{header:?}");
                assert!(
                    www_authenticate.contains("error=\"invalid_token\""),
                    "{header:?}: {www_authenticate}"
                );
            }
            other => panic!("{header:?}: {other:?}"),
        }
    }
}

/// A Bearer header that isn't one is `400 invalid_request`; another scheme
/// gets the bare `401` challenge (RFC 6750 §3.1).
#[tokio::test]
async fn malformed_and_foreign_authorization_headers() {
    let rs = resource_server();
    match rs.authenticate(Some("Bearer ")).await {
        AuthDecision::Challenge {
            status,
            www_authenticate,
            ..
        } => {
            assert_eq!(status, 400);
            assert!(
                www_authenticate.contains("invalid_request"),
                "{www_authenticate}"
            );
        }
        other => panic!("{other:?}"),
    }
    match rs.authenticate(Some("Basic dXNlcjpwYXNz")).await {
        AuthDecision::Challenge {
            status,
            www_authenticate,
            ..
        } => {
            assert_eq!(status, 401);
            assert!(!www_authenticate.contains("error="), "{www_authenticate}");
        }
        other => panic!("{other:?}"),
    }
}

const OTHER_SECRET: &[u8] = b"another-hmac-secret-thirty-two!!";
const OTHER_KID: &str = "other-1";
const OTHER_ISSUER: &str = "https://login.example.org";
const OTHER_RESOURCE: &str = "https://second.example.com";

/// An HS256 validator for `issuer`, trusting one key.
fn validator_for(secret: &[u8], kid: &str, issuer: &str) -> JwtValidator<StaticJwks> {
    let k = URL_SAFE_NO_PAD.encode(secret);
    let jwks = StaticJwks::from_json(
        &json!({ "keys": [ { "kty": "oct", "k": k, "alg": "HS256", "kid": kid } ]}).to_string(),
    )
    .unwrap();
    JwtValidator::new(jwks, RESOURCE, issuer).with_algorithms(vec![turbomcp_auth::Algorithm::HS256])
}

fn sign_with(secret: &[u8], kid: &str, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(kid.to_owned());
    encode(
        &header,
        claims,
        &EncodingKey::from_secret(secret).expect("a non-empty HMAC key"),
    )
    .expect("sign")
}

fn claims_from(issuer: &str) -> Value {
    let mut claims = good_claims();
    claims["iss"] = json!(issuer);
    claims
}

fn refusal(result: Result<turbomcp_auth::AuthPrincipal, turbomcp_auth::AuthError>) -> String {
    match result {
        Ok(principal) => panic!("accepted for {}", principal.subject),
        Err(e) => e.to_string(),
    }
}

/// Several issuers behind one resource: a token goes to the validator of
/// the issuer it names, so only that issuer's keys can verify it.
#[tokio::test]
async fn each_issuer_verifies_only_its_own_tokens() {
    use std::sync::Arc;
    use turbomcp_auth::{BearerValidator, IssuerValidators};
    let validators = IssuerValidators::default()
        .with_issuer(ISSUER, Arc::new(validator_for(SECRET, KID, ISSUER)))
        .with_issuer(
            OTHER_ISSUER,
            Arc::new(
                validator_for(OTHER_SECRET, OTHER_KID, OTHER_ISSUER).with_audience(OTHER_RESOURCE),
            ),
        );

    let first = validators.validate(&sign(good_claims())).await.unwrap();
    assert_eq!(first.claims["iss"], ISSUER);
    let second = validators
        .validate(&sign_with(
            OTHER_SECRET,
            OTHER_KID,
            &claims_from(OTHER_ISSUER),
        ))
        .await
        .unwrap();
    assert_eq!(second.claims["iss"], OTHER_ISSUER);

    // Naming the second issuer doesn't let the first's key sign for it.
    let forged = sign_with(SECRET, OTHER_KID, &claims_from(OTHER_ISSUER));
    assert!(refusal(validators.validate(&forged).await).contains("verification failed"));

    let stranger = sign(claims_from("https://evil.example.net"));
    assert!(
        refusal(validators.validate(&stranger).await).contains("untrusted issuer"),
        "untrusted issuer"
    );
    let no_issuer = sign(json!({ "sub": "user-42", "aud": RESOURCE, "exp": future_exp() }));
    for junk in ["not-a-jwt", no_issuer.as_str()] {
        assert!(
            refusal(validators.validate(junk).await).contains("missing issuer"),
            "{junk}"
        );
    }
    let huge = "a".repeat(64 * 1024 + 1);
    assert!(refusal(validators.validate(&huge).await).contains("byte limit"));

    assert_eq!(validators.audiences(), [RESOURCE, OTHER_RESOURCE]);
    let debug = format!("{validators:?}");
    assert!(
        debug.contains(ISSUER) && debug.contains(OTHER_ISSUER),
        "{debug}"
    );
}

/// The validator chosen by the token's (unverified) issuer must vouch for
/// that same issuer once the token is verified.
#[tokio::test]
async fn a_validator_vouching_for_another_issuer_is_refused() {
    use std::sync::Arc;
    use turbomcp_auth::{AuthError, AuthPrincipal, BearerValidator, IssuerValidators};

    struct Vouches(&'static str);
    impl BearerValidator for Vouches {
        fn validate<'a>(
            &'a self,
            _token: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AuthPrincipal, AuthError>> + Send + 'a>,
        > {
            Box::pin(async move {
                let mut claims = serde_json::Map::new();
                claims.insert("iss".into(), json!(self.0));
                Ok(AuthPrincipal::new("user-42", claims))
            })
        }
    }

    let validators = IssuerValidators::default()
        .with_issuer(ISSUER, Arc::new(Vouches("https://elsewhere.example.com")));
    assert!(refusal(validators.validate(&sign(good_claims())).await).contains("issuer mismatch"));
}

/// A validator takes more audiences and issuers, and its clock leeway is
/// its own to set.
#[tokio::test]
async fn a_validator_accepts_what_it_is_configured_for() {
    use turbomcp_auth::BearerValidator;
    let validator = validator_for(SECRET, KID, ISSUER)
        .with_audience(OTHER_RESOURCE)
        .with_issuer(OTHER_ISSUER);
    let mut claims = claims_from(OTHER_ISSUER);
    claims["aud"] = json!(OTHER_RESOURCE);
    validator.validate(&sign(claims)).await.unwrap();
    assert_eq!(validator.audiences(), [RESOURCE, OTHER_RESOURCE]);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut lately_expired = good_claims();
    lately_expired["exp"] = json!(now - 30);
    let token = sign(lately_expired);
    // The default leeway is a minute.
    validator.validate(&token).await.unwrap();
    let strict = validator_for(SECRET, KID, ISSUER).with_leeway(0);
    assert!(refusal(strict.validate(&token).await).contains("verification failed"));

    let huge = "a".repeat(64 * 1024 + 1);
    assert!(refusal(validator.validate(&huge).await).contains("byte limit"));
}
