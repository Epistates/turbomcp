//! Requests to an authorization server's token endpoint for the grants that
//! need no user (RFC 6749 §4.4, RFC 7523, RFC 8693): one POST, one JSON
//! answer, under the same network policy and HTTPS checks as every other
//! authorization request.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// The RFC 10070 / RFC 7523bis explicit JWT media type for client
/// authentication assertions (`client-authentication+jwt`).
pub const CLIENT_AUTHENTICATION_JWT_TYP: &str = "client-authentication+jwt";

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
        let has_secret = credentials
            .client_secret
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        if !has_secret {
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
        if credentials
            .client_secret
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        {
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

/// Async signer for `private_key_jwt` client authentication assertions
/// (RFC 7523 §2.2 / RFC 10070), enabling external KMS, Vault Transit, or
/// PKCS#11 HSM signing without key material entering process memory.
///
/// Called once immediately before each token request with the registered
/// `client_id` and the target server's `audience` (its issuer identifier per
/// RFC 10070). Implementations should mint a fresh, short-lived JWT with
/// `iss = sub = client_id`, `aud = audience`, and a unique `jti`.
pub trait ClientAssertionSigner: Send + Sync {
    /// Produce a fresh signed JWT client assertion for `client_id` at
    /// `audience`, wrapped in [`Zeroizing`] so it is wiped when dropped.
    fn sign_assertion<'a>(
        &'a self,
        client_id: &'a str,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>>;
}

/// The resolved authentication one token request uses. Kept private: the
/// public choice is [`ClientAuthMethod`], and key material lives only in the
/// flow configured with it.
#[derive(Clone, Copy)]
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
    PrivateKeyJwt(&'a dyn ClientAssertionSigner, &'a str),
}

impl core::fmt::Debug for TokenEndpointAuth<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::ClientSecretBasic => f.write_str("ClientSecretBasic"),
            Self::ClientSecretPost => f.write_str("ClientSecretPost"),
            Self::PrivateKeyJwt(_, _) => f.write_str("PrivateKeyJwt(..)"),
        }
    }
}

impl<'a> TokenEndpointAuth<'a> {
    /// Resolve the configured/derived method into the material one request
    /// needs, refusing a method this client has no credentials for rather
    /// than silently downgrading to another.
    pub(crate) fn resolve(
        method: ClientAuthMethod,
        credentials: &ClientCredentials,
        assertion: Option<(&'a dyn ClientAssertionSigner, &'a str)>,
    ) -> Result<Self, OAuthClientError> {
        let has_secret = credentials
            .client_secret
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        match method {
            ClientAuthMethod::None => Ok(Self::None),
            ClientAuthMethod::ClientSecretBasic if has_secret => Ok(Self::ClientSecretBasic),
            ClientAuthMethod::ClientSecretPost if has_secret => Ok(Self::ClientSecretPost),
            ClientAuthMethod::PrivateKeyJwt => match assertion {
                Some((signer, audience)) => Ok(Self::PrivateKeyJwt(signer, audience)),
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
/// §2.2 / RFC 10070): the authorization server holds the matching public key,
/// so no shared secret travels or sits in configuration. The OAuth client
/// credentials extension recommends it over `client_secret`.
///
/// `Debug` names the algorithm, key id, and explicit type, never the key or an
/// assertion.
#[cfg(feature = "jwt")]
#[derive(Clone)]
pub struct ClientAssertion {
    key: crate::SigningKey,
    algorithm: crate::Algorithm,
    key_id: Option<String>,
    typ: Option<String>,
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
            typ: None,
        }
    }

    /// Name the key (`kid`) the authorization server should verify with.
    #[must_use]
    pub fn with_key_id(mut self, kid: impl Into<String>) -> Self {
        self.key_id = Some(kid.into());
        self
    }

    /// Set the RFC 10070 explicit JWT header type `typ:
    /// "client-authentication+jwt"` to prevent cross-JWT substitution against
    /// authorization servers that enforce explicit typing.
    #[must_use]
    pub fn with_explicit_type(mut self) -> Self {
        self.typ = Some(CLIENT_AUTHENTICATION_JWT_TYP.to_owned());
        self
    }

    /// Override the JWT `typ` header value on signed client assertions.
    #[must_use]
    pub fn with_typ(mut self, typ: impl Into<String>) -> Self {
        self.typ = Some(typ.into());
        self
    }

    /// A fresh assertion for `client_id` at `audience` (the authorization
    /// server's issuer, as RFC 10070 directs): one minute's life and a
    /// random `jti`, so a captured one is useless soon and can't be replayed
    /// where the server tracks them. Returned wrapped in [`Zeroizing`].
    pub(crate) fn sign(
        &self,
        client_id: &str,
        audience: &str,
    ) -> Result<Zeroizing<String>, OAuthClientError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut header = jsonwebtoken::Header::new(self.algorithm.to_jwt());
        header.kid.clone_from(&self.key_id);
        if let Some(typ) = &self.typ {
            header.typ = Some(typ.clone());
        }
        let jti = random_urlsafe(24)?;
        let claims = serde_json::json!({
            "iss": client_id,
            "sub": client_id,
            "aud": audience,
            "iat": now,
            "exp": now.saturating_add(60),
            "jti": jti,
        });
        jsonwebtoken::encode(&header, &claims, &self.key.0)
            .map(Zeroizing::new)
            .map_err(|e| {
                OAuthClientError::TokenExchange(format!("could not sign the client assertion: {e}"))
            })
    }
}

#[cfg(feature = "jwt")]
impl ClientAssertionSigner for ClientAssertion {
    fn sign_assertion<'a>(
        &'a self,
        client_id: &'a str,
        audience: &'a str,
    ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>> {
        let signed = self.sign(client_id, audience);
        Box::pin(std::future::ready(signed))
    }
}

#[cfg(feature = "jwt")]
impl core::fmt::Debug for ClientAssertion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClientAssertion")
            .field("algorithm", &self.algorithm)
            .field("key_id", &self.key_id)
            .field("typ", &self.typ)
            .finish_non_exhaustive()
    }
}

/// The assertion type `private_key_jwt` sends (RFC 7523 §2.2).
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

/// DPoP proof signer and origin nonce cache attached to one token request.
#[derive(Clone, Copy)]
pub(crate) struct DpopRequestContext<'a> {
    pub(crate) signer: &'a dyn super::dpop::DpopSigner,
    pub(crate) nonces: &'a super::dpop::DpopNonceStore,
}

impl TokenResponse {
    /// The token set it grants; `requested` stands for the scopes when the
    /// server didn't say which it granted (RFC 6749 §5.1: it need not when
    /// they are the requested ones).
    ///
    /// # Errors
    /// [`OAuthClientError::UnsupportedTokenType`] when the access token isn't
    /// a `Bearer` token (RFC 6750).
    #[cfg(test)]
    pub(crate) fn into_token_set(self, requested: &[String]) -> Result<TokenSet, OAuthClientError> {
        self.into_token_set_for_dpop(requested, None, false)
    }

    /// Convert the token response into a [`TokenSet`], enforcing RFC 9449
    /// `token_type` consistency against whether a DPoP proof was sent
    /// (`dpop_jkt`) and whether DPoP is required (`dpop_required`).
    pub(crate) fn into_token_set_for_dpop(
        self,
        requested: &[String],
        dpop_jkt: Option<&str>,
        dpop_required: bool,
    ) -> Result<TokenSet, OAuthClientError> {
        if self.access_token.trim().is_empty() {
            return Err(OAuthClientError::TokenExchange(
                "the authorization server returned an empty access_token".into(),
            ));
        }
        let bound_jkt = match self.token_type.as_deref() {
            Some(token_type) if token_type.eq_ignore_ascii_case("dpop") => {
                let Some(jkt) = dpop_jkt else {
                    return Err(OAuthClientError::UnsupportedTokenType(
                        turbomcp_core::budget::shortened(token_type, 64).into_owned(),
                    ));
                };
                Some(jkt.to_owned())
            }
            None => {
                if dpop_required {
                    return Err(OAuthClientError::UnsupportedTokenType(
                        "Bearer (DPoP-bound token required)".into(),
                    ));
                }
                None
            }
            Some(token_type) if token_type.eq_ignore_ascii_case("bearer") => {
                if dpop_required {
                    return Err(OAuthClientError::UnsupportedTokenType(
                        "Bearer (DPoP-bound token required)".into(),
                    ));
                }
                None
            }
            Some(token_type) => {
                return Err(OAuthClientError::UnsupportedTokenType(
                    turbomcp_core::budget::shortened(token_type, 64).into_owned(),
                ));
            }
        };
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
            dpop_jkt: bound_jkt,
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
#[cfg(test)]
pub(crate) async fn post_form<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    network: &crate::NetworkPolicy,
    endpoint: &str,
    what: &str,
    credentials: &ClientCredentials,
    auth: TokenEndpointAuth<'_>,
    form: Vec<(&str, &str)>,
) -> Result<T, OAuthClientError> {
    post_form_optional_client_with_dpop(
        http,
        network,
        endpoint,
        what,
        Some(credentials),
        auth,
        form,
        None,
    )
    .await
}

/// POST `form` to `endpoint`, authenticated as `credentials`, optionally
/// attaching a DPoP proof and retrying once on `use_dpop_nonce` (RFC 9449 §8).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_form_with_dpop<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    network: &crate::NetworkPolicy,
    endpoint: &str,
    what: &str,
    credentials: &ClientCredentials,
    auth: TokenEndpointAuth<'_>,
    form: Vec<(&str, &str)>,
    dpop: Option<DpopRequestContext<'_>>,
) -> Result<T, OAuthClientError> {
    post_form_optional_client_with_dpop(
        http,
        network,
        endpoint,
        what,
        Some(credentials),
        auth,
        form,
        dpop,
    )
    .await
}

/// POST `form` to `endpoint` with optional client authentication (for grants
/// like RFC 7523 §2.1 `jwt-bearer` where the assertion itself may authenticate
/// the workload without a separate `client_id`), optionally attaching a DPoP
/// proof and retrying once on `use_dpop_nonce` (RFC 9449 §8).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_form_optional_client_with_dpop<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    network: &crate::NetworkPolicy,
    endpoint: &str,
    what: &str,
    credentials: Option<&ClientCredentials>,
    auth: TokenEndpointAuth<'_>,
    form: Vec<(&str, &str)>,
    dpop: Option<DpopRequestContext<'_>>,
) -> Result<T, OAuthClientError> {
    require_secure_url(endpoint, what)?;
    network
        .validate_url(endpoint)
        .map_err(OAuthClientError::Discovery)?;
    if let Some(credentials) = credentials
        && credentials.client_id.trim().is_empty()
    {
        return Err(OAuthClientError::Registration(
            "client_id must not be empty".into(),
        ));
    }

    for attempt in 0..2u8 {
        let mut request = http.post(endpoint).header("accept", "application/json");
        let mut attempt_form = form.clone();
        let assertion: Zeroizing<String>;
        if let Some(credentials) = credentials {
            let secret = credentials.client_secret.as_ref().filter(|s| !s.is_empty());
            match (secret, auth) {
                (_, TokenEndpointAuth::PrivateKeyJwt(signer, audience)) => {
                    assertion = signer
                        .sign_assertion(&credentials.client_id, audience)
                        .await?;
                    if assertion.trim().is_empty() {
                        return Err(OAuthClientError::TokenExchange(
                            "client assertion signer returned an empty assertion".into(),
                        ));
                    }
                    attempt_form.push(("client_id", &credentials.client_id));
                    attempt_form.push(("client_assertion_type", JWT_BEARER_ASSERTION));
                    attempt_form.push(("client_assertion", assertion.as_str()));
                }
                (Some(secret), TokenEndpointAuth::ClientSecretBasic) => {
                    let encoded_id = crate::network::form_urlencode(&credentials.client_id);
                    let encoded_secret = Zeroizing::new(crate::network::form_urlencode(secret));
                    request = request.basic_auth(encoded_id, Some(encoded_secret.as_str()));
                }
                (Some(secret), TokenEndpointAuth::ClientSecretPost) => {
                    attempt_form.push(("client_id", &credentials.client_id));
                    attempt_form.push(("client_secret", secret.as_str()));
                }
                (
                    None,
                    TokenEndpointAuth::ClientSecretBasic | TokenEndpointAuth::ClientSecretPost,
                ) => {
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
                    attempt_form.push(("client_id", &credentials.client_id));
                }
            }
        }
        if let Some(dpop_ctx) = dpop {
            let cached_nonce = dpop_ctx.nonces.get(endpoint);
            let proof = super::dpop::sign_dpop_proof(
                dpop_ctx.signer,
                "POST",
                endpoint,
                None,
                cached_nonce.as_deref(),
            )
            .await?;
            let mut header_value =
                reqwest::header::HeaderValue::from_str(proof.as_str()).map_err(|_| {
                    OAuthClientError::TokenExchange("invalid DPoP proof header value".into())
                })?;
            header_value.set_sensitive(true);
            request = request.header("dpop", header_value);
        }
        let response = network
            .send(http, request.form(&attempt_form))
            .await
            .map_err(OAuthClientError::TokenExchange)?;
        let status = response.status();
        let resp_nonce = response
            .headers()
            .get("dpop-nonce")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if let (Some(dpop_ctx), Some(nonce)) = (dpop, resp_nonce.as_deref()) {
            let _ = dpop_ctx.nonces.set(endpoint, nonce);
        }
        // The access and refresh tokens are in here: wiped once parsed.
        let body = network
            .secret_body(response)
            .await
            .map_err(OAuthClientError::TokenExchange)?;
        if !status.is_success() {
            // An OAuth error body on a 4xx is the server's answer; anything else
            // (a 5xx, an HTML error page) is a failure to get one. Bound both
            // fields so a misbehaving server cannot bloat logs or error strings.
            if let Ok(e) = serde_json::from_slice::<TokenError>(&body) {
                if attempt == 0
                    && status == reqwest::StatusCode::BAD_REQUEST
                    && dpop.is_some()
                    && e.error == "use_dpop_nonce"
                    && resp_nonce
                        .as_deref()
                        .is_some_and(super::dpop::validate_dpop_nonce)
                {
                    continue;
                }
                if status.is_client_error() {
                    return Err(OAuthClientError::TokenRejected {
                        error: turbomcp_core::budget::shortened(&e.error, 128).into_owned(),
                        description: e.error_description.map(|d| {
                            let bounded = turbomcp_core::budget::shortened(&d, 512);
                            format!("{what}: {bounded}")
                        }),
                    });
                }
                return Err(OAuthClientError::TokenExchange(format!(
                    "{what}: {}",
                    turbomcp_core::budget::shortened(&e.error, 128)
                )));
            }
            return Err(OAuthClientError::TokenExchange(format!(
                "{what}: http status {status}"
            )));
        }
        return serde_json::from_slice(&body).map_err(|e| {
            OAuthClientError::TokenExchange(format!("{what}: malformed answer: {e}"))
        });
    }
    Err(OAuthClientError::TokenExchange(format!(
        "{what}: DPoP nonce retry exhausted"
    )))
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

    #[test]
    fn empty_access_token_is_rejected() {
        for empty in ["", "   ", "\t\n"] {
            let resp = TokenResponse {
                access_token: Zeroizing::new(empty.to_owned()),
                token_type: Some("Bearer".into()),
                issued_token_type: None,
                refresh_token: None,
                expires_in: Some(60),
                scope: None,
            };
            assert!(
                matches!(
                    resp.into_token_set(&[]),
                    Err(OAuthClientError::TokenExchange(_))
                ),
                "empty access_token {empty:?} must fail"
            );
        }
    }

    #[test]
    fn empty_client_secret_is_treated_as_absent() {
        let empty_secret = ClientCredentials::confidential("client", "");
        assert_eq!(
            ClientAuthMethod::for_credentials(&empty_secret),
            ClientAuthMethod::None
        );
        assert_eq!(
            ClientAuthMethod::for_server(
                &metadata(&["none", "client_secret_basic"]),
                &empty_secret
            ),
            ClientAuthMethod::None
        );
        assert!(matches!(
            TokenEndpointAuth::resolve(ClientAuthMethod::ClientSecretBasic, &empty_secret, None),
            Err(OAuthClientError::ClientAuthUnavailable { .. })
        ));
    }

    #[cfg(feature = "jwt")]
    #[test]
    fn client_assertion_supports_rfc_10070_explicit_type_and_zeroizing() {
        let key = crate::SigningKey::from_secret(b"rfc10070-test-key-32-bytes-long!").unwrap();
        let default_assertion = ClientAssertion::new(key.clone(), crate::Algorithm::HS256);
        let default_jwt = default_assertion
            .sign("cid", "https://as.example")
            .expect("signed");
        let default_header = jsonwebtoken::decode_header(default_jwt.as_str()).unwrap();
        assert_eq!(default_header.typ.as_deref(), Some("JWT"));

        let typed = ClientAssertion::new(key, crate::Algorithm::HS256)
            .with_key_id("k1")
            .with_explicit_type();
        let typed_jwt = typed.sign("cid", "https://as.example").expect("signed");
        let typed_header = jsonwebtoken::decode_header(typed_jwt.as_str()).unwrap();
        assert_eq!(
            typed_header.typ.as_deref(),
            Some(CLIENT_AUTHENTICATION_JWT_TYP)
        );
        assert_eq!(typed_header.kid.as_deref(), Some("k1"));
    }

    #[tokio::test]
    async fn external_async_client_assertion_signer_is_invoked() {
        use axum::{Json, Router, extract::Form, routing::post};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        struct CustomSigner {
            seen: Arc<Mutex<Vec<(String, String)>>>,
        }

        impl ClientAssertionSigner for CustomSigner {
            fn sign_assertion<'a>(
                &'a self,
                client_id: &'a str,
                audience: &'a str,
            ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>> {
                let seen = Arc::clone(&self.seen);
                let client_id = client_id.to_owned();
                let audience = audience.to_owned();
                Box::pin(async move {
                    seen.lock().unwrap().push((client_id, audience));
                    Ok(Zeroizing::new("kms.signed.assertion".to_owned()))
                })
            }
        }

        let captured: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::default();
        let captured_in = Arc::clone(&captured);
        let app = Router::new().route(
            "/token",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let captured_in = Arc::clone(&captured_in);
                async move {
                    captured_in.lock().unwrap().push(form);
                    Json(serde_json::json!({
                        "access_token": "tok",
                        "token_type": "Bearer",
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/token", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let seen = Arc::default();
        let signer = CustomSigner {
            seen: Arc::clone(&seen),
        };
        let policy = crate::NetworkPolicy::default();
        let http = policy.http_client().unwrap();
        let creds = ClientCredentials::public("kms-client");
        let resp: TokenResponse = post_form(
            &http,
            &policy,
            &url,
            "token",
            &creds,
            TokenEndpointAuth::PrivateKeyJwt(&signer, "https://as.example"),
            vec![("grant_type", "client_credentials")],
        )
        .await
        .expect("external signer succeeds");
        assert_eq!(resp.access_token.as_str(), "tok");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("kms-client".to_owned(), "https://as.example".to_owned())]
        );
        let sent = &captured.lock().unwrap()[0];
        assert_eq!(sent["client_id"], "kms-client");
        assert_eq!(sent["client_assertion_type"], JWT_BEARER_ASSERTION);
        assert_eq!(sent["client_assertion"], "kms.signed.assertion");
        task.abort();
    }
}
