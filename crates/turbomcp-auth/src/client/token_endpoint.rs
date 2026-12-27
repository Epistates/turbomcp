//! Requests to an authorization server's token endpoint for the grants that
//! need no user (RFC 6749 §4.4, RFC 7523, RFC 8693): one POST, one JSON
//! answer, under the same network policy and HTTPS checks as every other
//! authorization request.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Generate `n` cryptographically random bytes encoded as unpadded base64url
/// (for PKCE verifiers, CSRF `state`, and `private_key_jwt` `jti`s).
pub(crate) fn random_urlsafe(n: usize) -> Result<String, OAuthClientError> {
    let mut buf = Zeroizing::new(vec![0u8; n]);
    getrandom::fill(&mut buf)
        .map_err(|e| OAuthClientError::TokenExchange(format!("OS CSPRNG unavailable: {e}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&*buf))
}

use super::discovery::{AuthorizationServerMetadata, require_secure_url};
use super::registration::ClientCredentials;
use super::{OAuthClientError, TokenSet};

/// How an OAuth client authenticates at an authorization server's token
/// endpoint (RFC 6749 §2.3, RFC 7523).
///
/// This is the token-endpoint counterpart to the resource server's
/// introspection `ClientAuth`: the two are deliberately separate because a
/// bearer token authenticates a resource server, not an OAuth client grant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ClientAuthMethod {
    /// No client authentication: only the `client_id` in the form body.
    #[serde(rename = "none")]
    None,
    /// The client secret in `Authorization: Basic`.
    #[serde(rename = "client_secret_basic")]
    #[default]
    ClientSecretBasic,
    /// The client id and secret in the form body.
    #[serde(rename = "client_secret_post")]
    ClientSecretPost,
    /// A signed client assertion (RFC 7523 `private_key_jwt`).
    #[serde(rename = "private_key_jwt")]
    PrivateKeyJwt,
}

impl ClientAuthMethod {
    /// The RFC 8414 / RFC 7591 wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ClientSecretBasic => "client_secret_basic",
            Self::ClientSecretPost => "client_secret_post",
            Self::PrivateKeyJwt => "private_key_jwt",
        }
    }

    /// Parse a wire name; `None` for a method this client does not implement
    /// (for example `tls_client_auth`).
    #[must_use]
    pub fn from_wire(method: &str) -> Option<Self> {
        match method {
            "none" => Some(Self::None),
            "client_secret_basic" => Some(Self::ClientSecretBasic),
            "client_secret_post" => Some(Self::ClientSecretPost),
            "private_key_jwt" => Some(Self::PrivateKeyJwt),
            _ => None,
        }
    }

    /// The method `credentials` were registered with, when it is one this
    /// client implements.
    #[must_use]
    pub fn from_credentials(credentials: &ClientCredentials) -> Option<Self> {
        credentials
            .token_endpoint_auth_method
            .as_deref()
            .and_then(Self::from_wire)
    }

    /// How `credentials` authenticate at `server`: the method registration
    /// recorded, else what the authorization server advertises, else the
    /// RFC 8414 default (`client_secret_basic` for a confidential client,
    /// `none` for a public one).
    #[must_use]
    pub fn for_server(
        server: &AuthorizationServerMetadata,
        credentials: &ClientCredentials,
    ) -> Self {
        if let Some(method) = Self::from_credentials(credentials) {
            return method;
        }
        let Some(methods) = &server.token_endpoint_auth_methods_supported else {
            return Self::default_for(credentials);
        };
        let supports = |name: &str| methods.iter().any(|method| method == name);
        if credentials.client_secret.is_none() {
            if supports("none") {
                return Self::None;
            }
            if supports("private_key_jwt") {
                return Self::PrivateKeyJwt;
            }
        }
        if supports("client_secret_basic") {
            Self::ClientSecretBasic
        } else if supports("client_secret_post") {
            Self::ClientSecretPost
        } else if supports("private_key_jwt") {
            Self::PrivateKeyJwt
        } else if supports("none") {
            Self::None
        } else {
            Self::default_for(credentials)
        }
    }

    /// How `credentials` authenticate when no authorization-server metadata
    /// is available (an identity provider's token endpoint, for example).
    #[must_use]
    pub fn for_credentials(credentials: &ClientCredentials) -> Self {
        Self::from_credentials(credentials).unwrap_or_else(|| Self::default_for(credentials))
    }

    fn default_for(credentials: &ClientCredentials) -> Self {
        if credentials.client_secret.is_some() {
            Self::ClientSecretBasic
        } else {
            Self::None
        }
    }
}

impl core::fmt::Display for ClientAuthMethod {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl core::str::FromStr for ClientAuthMethod {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_wire(s).ok_or(())
    }
}

/// The resolved authentication one token request uses. Kept private: the
/// public choice is [`ClientAuthMethod`], and key material lives only in the
/// flow configured with it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TokenEndpointAuth<'a> {
    /// No client authentication: the `client_id` in the body, even when the
    /// client holds a secret (`none`).
    None,
    /// The secret in `Authorization: Basic`.
    ClientSecretBasic,
    /// The secret in the body (`client_secret_post`).
    ClientSecretPost,
    /// A signed assertion (`private_key_jwt`, RFC 7523), audienced to the
    /// named issuer.
    PrivateKeyJwt(&'a ClientAssertion, &'a str),
}

impl<'a> TokenEndpointAuth<'a> {
    /// Resolve the configured/derived method into the material one request
    /// needs, refusing a method this client has no credentials for rather
    /// than silently downgrading to another.
    pub(crate) fn resolve(
        method: ClientAuthMethod,
        credentials: &ClientCredentials,
        assertion: Option<(&'a ClientAssertion, &'a str)>,
    ) -> Result<Self, OAuthClientError> {
        match method {
            ClientAuthMethod::None => Ok(Self::None),
            ClientAuthMethod::ClientSecretBasic if credentials.client_secret.is_some() => {
                Ok(Self::ClientSecretBasic)
            }
            ClientAuthMethod::ClientSecretPost if credentials.client_secret.is_some() => {
                Ok(Self::ClientSecretPost)
            }
            ClientAuthMethod::PrivateKeyJwt => match assertion {
                Some((assertion, audience)) => Ok(Self::PrivateKeyJwt(assertion, audience)),
                None => Err(OAuthClientError::ClientAuthUnavailable {
                    method,
                    requirement: "a ClientAssertion (with_private_key_jwt)",
                }),
            },
            ClientAuthMethod::ClientSecretBasic | ClientAuthMethod::ClientSecretPost => {
                Err(OAuthClientError::ClientAuthUnavailable {
                    method,
                    requirement: "a client secret",
                })
            }
        }
    }
}

/// A key this client signs `private_key_jwt` assertions with (RFC 7523
/// §2.2): the authorization server holds the matching public key, so no
/// shared secret travels or sits in configuration. The OAuth client
/// credentials extension recommends it over `client_secret`.
///
/// `Debug` names the algorithm and key id, never the key or an assertion.
#[derive(Clone)]
pub struct ClientAssertion {
    #[cfg(feature = "jwt")]
    key: crate::SigningKey,
    #[cfg(feature = "jwt")]
    algorithm: crate::Algorithm,
    #[cfg(feature = "jwt")]
    key_id: Option<String>,
}

#[cfg(feature = "jwt")]
impl ClientAssertion {
    /// Sign with `key` using `algorithm` (e.g.
    /// `SigningKey::from_rsa_pem(…)` with `Algorithm::RS256`, or an EC key
    /// with `ES256`).
    #[must_use]
    pub fn new(key: crate::SigningKey, algorithm: crate::Algorithm) -> Self {
        Self {
            key,
            algorithm,
            key_id: None,
        }
    }

    /// Name the key (`kid`) the authorization server should verify with.
    #[must_use]
    pub fn with_key_id(mut self, kid: impl Into<String>) -> Self {
        self.key_id = Some(kid.into());
        self
    }

    /// A fresh assertion for `client_id` at `audience` (the authorization
    /// server's issuer, as RFC 7523bis directs): one minute's life and a
    /// random `jti`, so a captured one is useless soon and can't be replayed
    /// where the server tracks them.
    pub(crate) fn sign(&self, client_id: &str, audience: &str) -> Result<String, OAuthClientError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut header = jsonwebtoken::Header::new(self.algorithm.to_jwt());
        header.kid.clone_from(&self.key_id);
        let jti = random_urlsafe(24)?;
        let claims = serde_json::json!({
            "iss": client_id,
            "sub": client_id,
            "aud": audience,
            "iat": now,
            "exp": now.saturating_add(60),
            "jti": jti,
        });
        jsonwebtoken::encode(&header, &claims, &self.key.0).map_err(|e| {
            OAuthClientError::TokenExchange(format!("could not sign the client assertion: {e}"))
        })
    }
}

impl core::fmt::Debug for ClientAssertion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut out = f.debug_struct("ClientAssertion");
        #[cfg(feature = "jwt")]
        out.field("algorithm", &self.algorithm)
            .field("key_id", &self.key_id);
        out.finish_non_exhaustive()
    }
}

/// The assertion type `private_key_jwt` sends (RFC 7523 §2.2).
#[cfg(feature = "jwt")]
const JWT_BEARER_ASSERTION: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

/// A token endpoint's success answer (RFC 6749 §5.1, with RFC 8693's
/// `issued_token_type`).
#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    pub(crate) access_token: Zeroizing<String>,
    /// RFC 6749 §5.1 makes it REQUIRED; servers that leave it out exist, and
    /// mean `Bearer`.
    #[serde(default)]
    pub(crate) token_type: Option<String>,
    #[serde(default)]
    pub(crate) issued_token_type: Option<String>,
    #[serde(default)]
    pub(crate) refresh_token: Option<Zeroizing<String>>,
    #[serde(default)]
    pub(crate) expires_in: Option<u64>,
    #[serde(default)]
    pub(crate) scope: Option<String>,
}

impl TokenResponse {
    /// The token set it grants; `requested` stands for the scopes when the
    /// server didn't say which it granted (RFC 6749 §5.1: it need not when
    /// they are the requested ones).
    ///
    /// # Errors
    /// [`OAuthClientError::UnsupportedTokenType`] when the access token isn't
    /// a `Bearer` token (RFC 6750): this client presents tokens no other way,
    /// and a DPoP-bound token sent as a bearer is only refused by the server.
    pub(crate) fn into_token_set(self, requested: &[String]) -> Result<TokenSet, OAuthClientError> {
        if let Some(token_type) = &self.token_type
            && !token_type.eq_ignore_ascii_case("bearer")
        {
            return Err(OAuthClientError::UnsupportedTokenType(
                turbomcp_core::budget::shortened(token_type, 64).into_owned(),
            ));
        }
        let expires_at_epoch_secs = self.expires_in.map(|ttl| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .saturating_add(ttl)
        });
        Ok(TokenSet {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at_epoch_secs,
            scopes: self
                .scope
                .map_or_else(|| requested.to_vec(), |s| split_scopes(&s)),
        })
    }
}

#[derive(Deserialize)]
struct TokenError {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// POST `form` to `endpoint`, authenticated as `credentials`, and parse the
/// JSON answer (or the RFC 6749 §5.2 error).
pub(crate) async fn post_form<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    network: &crate::NetworkPolicy,
    endpoint: &str,
    what: &str,
    credentials: &ClientCredentials,
    auth: TokenEndpointAuth<'_>,
    mut form: Vec<(&str, &str)>,
) -> Result<T, OAuthClientError> {
    require_secure_url(endpoint, what)?;
    network
        .validate_url(endpoint)
        .map_err(OAuthClientError::Discovery)?;
    let mut request = http.post(endpoint).header("accept", "application/json");
    #[cfg(feature = "jwt")]
    let assertion;
    match (&credentials.client_secret, auth) {
        (_, TokenEndpointAuth::PrivateKeyJwt(key, audience)) => {
            #[cfg(feature = "jwt")]
            {
                assertion = Zeroizing::new(key.sign(&credentials.client_id, audience)?);
                form.push(("client_id", &credentials.client_id));
                form.push(("client_assertion_type", JWT_BEARER_ASSERTION));
                form.push(("client_assertion", assertion.as_str()));
            }
            #[cfg(not(feature = "jwt"))]
            {
                let _ = (key, audience);
                return Err(OAuthClientError::ClientAuthUnavailable {
                    method: ClientAuthMethod::PrivateKeyJwt,
                    requirement: "the `jwt` feature",
                });
            }
        }
        (Some(secret), TokenEndpointAuth::ClientSecretBasic) => {
            let encoded_id = crate::network::form_urlencode(&credentials.client_id);
            let encoded_secret = Zeroizing::new(crate::network::form_urlencode(secret));
            request = request.basic_auth(encoded_id, Some(encoded_secret.as_str()));
        }
        (Some(secret), TokenEndpointAuth::ClientSecretPost) => {
            form.push(("client_id", &credentials.client_id));
            form.push(("client_secret", secret.as_str()));
        }
        (None, TokenEndpointAuth::ClientSecretBasic | TokenEndpointAuth::ClientSecretPost) => {
            return Err(OAuthClientError::ClientAuthUnavailable {
                method: if matches!(auth, TokenEndpointAuth::ClientSecretBasic) {
                    ClientAuthMethod::ClientSecretBasic
                } else {
                    ClientAuthMethod::ClientSecretPost
                },
                requirement: "a client secret",
            });
        }
        (None, _) | (_, TokenEndpointAuth::None) => {
            form.push(("client_id", &credentials.client_id));
        }
    }
    let response = network
        .send(http, request.form(&form))
        .await
        .map_err(OAuthClientError::TokenExchange)?;
    let status = response.status();
    // The access and refresh tokens are in here: wiped once parsed.
    let body = network
        .secret_body(response)
        .await
        .map_err(OAuthClientError::TokenExchange)?;
    if !status.is_success() {
        // An OAuth error body on a 4xx is the server's answer; anything else
        // (a 5xx, an HTML error page) is a failure to get one. Bound both
        // fields so a misbehaving server cannot bloat logs or error strings.
        return Err(match serde_json::from_slice::<TokenError>(&body) {
            Ok(e) if status.is_client_error() => OAuthClientError::TokenRejected {
                error: turbomcp_core::budget::shortened(&e.error, 128).into_owned(),
                description: e.error_description.map(|d| {
                    let bounded = turbomcp_core::budget::shortened(&d, 512);
                    format!("{what}: {bounded}")
                }),
            },
            Ok(e) => OAuthClientError::TokenExchange(format!(
                "{what}: {}",
                turbomcp_core::budget::shortened(&e.error, 128)
            )),
            Err(_) => OAuthClientError::TokenExchange(format!("{what}: http status {status}")),
        });
    }
    serde_json::from_slice(&body)
        .map_err(|e| OAuthClientError::TokenExchange(format!("{what}: malformed answer: {e}")))
}

/// Refuse a grant the server says it doesn't support (RFC 8414
/// `grant_types_supported`; absent, nothing is known and the request is
/// made).
pub(crate) fn require_grant(
    server: &AuthorizationServerMetadata,
    grant_type: &str,
) -> Result<(), OAuthClientError> {
    match &server.grant_types_supported {
        Some(grants) if !grants.iter().any(|g| g == grant_type) => {
            Err(OAuthClientError::Discovery(format!(
                "authorization server {} does not support the `{grant_type}` grant",
                server.issuer
            )))
        }
        _ => Ok(()),
    }
}

pub(crate) fn split_scopes(scope: &str) -> Vec<String> {
    scope.split_whitespace().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(methods: &[&str]) -> AuthorizationServerMetadata {
        serde_json::from_value(serde_json::json!({
            "issuer": "https://as.example",
            "token_endpoint": "https://as.example/token",
            "token_endpoint_auth_methods_supported": methods,
        }))
        .expect("metadata")
    }

    #[test]
    fn client_auth_method_has_one_wire_name_in_each_direction() {
        for (method, wire) in [
            (ClientAuthMethod::None, "none"),
            (ClientAuthMethod::ClientSecretBasic, "client_secret_basic"),
            (ClientAuthMethod::ClientSecretPost, "client_secret_post"),
            (ClientAuthMethod::PrivateKeyJwt, "private_key_jwt"),
        ] {
            assert_eq!(method.as_str(), wire);
            assert_eq!(wire.parse::<ClientAuthMethod>(), Ok(method));
            assert_eq!(ClientAuthMethod::from_wire(wire), Some(method));
            assert_eq!(serde_json::to_value(method).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<ClientAuthMethod>(serde_json::json!(wire)).unwrap(),
                method
            );
            assert_eq!(method.to_string(), wire);
        }
        assert_eq!(ClientAuthMethod::from_wire("tls_client_auth"), None);
        assert!("tls_client_auth".parse::<ClientAuthMethod>().is_err());
    }

    #[test]
    fn auth_method_uses_registration_then_server_metadata_then_defaults() {
        let registered = ClientCredentials::public("client")
            .with_client_auth_method(ClientAuthMethod::PrivateKeyJwt);
        assert_eq!(
            ClientAuthMethod::for_server(&metadata(&["none"]), &registered),
            ClientAuthMethod::PrivateKeyJwt,
            "what DCR registered is what the server will enforce"
        );

        let public = ClientCredentials::public("client");
        assert_eq!(
            ClientAuthMethod::for_server(&metadata(&["none", "private_key_jwt"]), &public),
            ClientAuthMethod::None
        );

        let confidential = ClientCredentials::confidential("client", "secret");
        assert_eq!(
            ClientAuthMethod::for_server(&metadata(&["client_secret_post"]), &confidential),
            ClientAuthMethod::ClientSecretPost
        );
        assert_eq!(
            ClientAuthMethod::for_server(
                &metadata(&["private_key_jwt", "client_secret_basic"]),
                &confidential
            ),
            ClientAuthMethod::ClientSecretBasic
        );
        assert_eq!(
            ClientAuthMethod::for_credentials(&confidential),
            ClientAuthMethod::ClientSecretBasic
        );
        assert_eq!(
            ClientAuthMethod::for_credentials(&public),
            ClientAuthMethod::None
        );
    }

    #[test]
    fn resolving_auth_refuses_to_downgrade_when_material_is_missing() {
        let public = ClientCredentials::public("client");
        for method in [
            ClientAuthMethod::ClientSecretBasic,
            ClientAuthMethod::ClientSecretPost,
        ] {
            let err = TokenEndpointAuth::resolve(method, &public, None).unwrap_err();
            assert!(
                matches!(
                    err,
                    OAuthClientError::ClientAuthUnavailable {
                        method: actual,
                        requirement: "a client secret"
                    } if actual == method
                ),
                "{err}"
            );
        }

        let err = TokenEndpointAuth::resolve(
            ClientAuthMethod::PrivateKeyJwt,
            &ClientCredentials::confidential("client", "secret"),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                OAuthClientError::ClientAuthUnavailable {
                    method: ClientAuthMethod::PrivateKeyJwt,
                    requirement: "a ClientAssertion (with_private_key_jwt)"
                }
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn oversized_token_error_fields_are_bounded() {
        use axum::{Json, Router, http::StatusCode, routing::post};
        let huge_err = "e".repeat(2000);
        let huge_desc = "d".repeat(5000);
        let app = Router::new().route(
            "/token",
            post(move || {
                let err = huge_err.clone();
                let desc = huge_desc.clone();
                async move {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": err,
                            "error_description": desc,
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let policy = crate::NetworkPolicy::default();
        let http = policy.http_client().unwrap();
        let creds = ClientCredentials::public("c");
        let err = post_form::<TokenResponse>(
            &http,
            &policy,
            &url,
            "token",
            &creds,
            TokenEndpointAuth::None,
            vec![("grant_type", "client_credentials")],
        )
        .await
        .err()
        .expect("400 must fail");
        match err {
            OAuthClientError::TokenRejected { error, description } => {
                assert!(error.len() <= 128 + "…".len(), "error len: {}", error.len());
                let desc = description.expect("description");
                assert!(
                    desc.len() <= "token: ".len() + 512 + "…".len(),
                    "desc len: {}",
                    desc.len()
                );
            }
            other => panic!("expected TokenRejected, got {other:?}"),
        }
        task.abort();
    }
}
