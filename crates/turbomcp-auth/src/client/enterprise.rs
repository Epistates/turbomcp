//! Enterprise-Managed Authorization (`io.modelcontextprotocol/enterprise-managed-authorization`,
//! SEP-990 / RFC 10070): the organization's identity provider decides which MCP
//! servers an employee may use, and the client never sends the user through the
//! MCP server's own authorization screen.
//!
//! The client already holds an identity assertion from the user's SSO login
//! (an OpenID ID Token, SAML 2.0 assertion, or refresh token).
//! [`EnterpriseAuthorization`] turns it into an access token for one MCP server
//! in two exchanges:
//!
//! 1. **Token exchange at the IdP** (RFC 8693): the assertion for an
//!    *Identity Assertion JWT Authorization Grant*, an ID-JAG, issued for the
//!    MCP server's authorization server. The IdP evaluates its policy here; a
//!    user who may not use the server gets no ID-JAG. The response and ID-JAG
//!    JWT structure/claims are strictly validated before the assertion is ever
//!    presented to the resource authorization server.
//! 2. **JWT bearer grant at the MCP authorization server** (RFC 7523): the
//!    ID-JAG for an access token, audience-restricted to the MCP server.
//!
//! Discovery is the MCP server's own (RFC 9728, then RFC 8414), and by default
//! the authorization server must advertise the ID-JAG profile
//! (`authorization_grant_profiles_supported` containing
//! [`ID_JAG_PROFILE`]) or the flow is refused before anything is sent.
//! Every endpoint passes the same [`NetworkPolicy`](crate::NetworkPolicy)
//! and HTTPS checks as the authorization-code flow.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::Deserialize;
use zeroize::Zeroizing;

use super::OAuthClientError;
use super::TokenSet;
use super::challenge::BearerChallenge;
use super::discovery::{
    AuthorizationServerMetadata, discover_with_policy, require_issuer_url, same_issuer,
};
use super::dpop::{DpopClientState, DpopMode, DpopSigner};
use super::flow::Discovered;
use super::registration::ClientCredentials;
use super::token_endpoint::{
    ClientAssertionSigner, ClientAuthMethod, DpopRequestContext, TokenEndpointAuth, TokenResponse,
    post_form_with_dpop, require_grant,
};

/// The extension's identifier, declared in the client's capabilities.
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/enterprise-managed-authorization";

/// The grant profile an authorization server advertises when it accepts
/// ID-JAGs.
pub const ID_JAG_PROFILE: &str = "urn:ietf:params:oauth:grant-profile:id-jag";

const TOKEN_EXCHANGE_GRANT: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ID_JAG_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:id-jag";
const ID_JAG_JWT_TYP: &str = "oauth-id-jag+jwt";

/// What kind of identity assertion the client holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AssertionKind {
    /// An OpenID Connect ID Token.
    IdToken,
    /// A SAML 2.0 assertion.
    Saml2,
    /// A refresh token the IdP issued with the SSO login.
    RefreshToken,
}

impl AssertionKind {
    fn token_type(self) -> &'static str {
        match self {
            Self::IdToken => "urn:ietf:params:oauth:token-type:id_token",
            Self::Saml2 => "urn:ietf:params:oauth:token-type:saml2",
            Self::RefreshToken => "urn:ietf:params:oauth:token-type:refresh_token",
        }
    }
}

/// The user's identity assertion from SSO. Wiped from memory when dropped;
/// `Debug` never renders it.
#[derive(Clone)]
pub struct IdentityAssertion {
    token: Zeroizing<String>,
    kind: AssertionKind,
}

impl std::fmt::Debug for IdentityAssertion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityAssertion")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl IdentityAssertion {
    /// An assertion of `kind`.
    #[must_use]
    pub fn new(token: impl Into<String>, kind: AssertionKind) -> Self {
        Self {
            token: Zeroizing::new(token.into()),
            kind,
        }
    }

    /// An OpenID Connect ID Token.
    #[must_use]
    pub fn id_token(token: impl Into<String>) -> Self {
        Self::new(token, AssertionKind::IdToken)
    }

    /// The assertion itself: a credential, not for logs.
    #[must_use]
    pub fn secret(&self) -> &str {
        &self.token
    }
}

/// The organization's identity provider: its issuer identifier (recommended
/// for RFC 10070 `aud` and ID-JAG `iss` binding), its token endpoint, and the
/// client's credentials there (the ones it uses for the SSO login).
#[derive(Clone)]
pub struct IdentityProvider {
    issuer: Option<String>,
    token_endpoint: String,
    credentials: ClientCredentials,
    auth_method: Option<ClientAuthMethod>,
    assertion_signer: Option<Arc<dyn ClientAssertionSigner>>,
}

impl std::panic::UnwindSafe for IdentityProvider {}
impl std::panic::RefUnwindSafe for IdentityProvider {}

impl std::fmt::Debug for IdentityProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityProvider")
            .field(
                "issuer",
                &self
                    .issuer
                    .as_deref()
                    .map(crate::network::sanitize_url_for_debug),
            )
            .field(
                "token_endpoint",
                &crate::network::sanitize_url_for_debug(&self.token_endpoint),
            )
            .field("credentials", &self.credentials)
            .field("auth_method", &self.auth_method)
            .finish_non_exhaustive()
    }
}

impl IdentityProvider {
    /// The IdP whose token endpoint is `token_endpoint`, where this client is
    /// `credentials`. Prefer [`with_issuer`](Self::with_issuer) so that
    /// `private_key_jwt` assertions use the IdP's issuer identifier as `aud`
    /// (RFC 10070) and the returned ID-JAG's `iss` claim is pinned to it.
    #[must_use]
    pub fn new(token_endpoint: impl Into<String>, credentials: ClientCredentials) -> Self {
        Self {
            issuer: None,
            token_endpoint: token_endpoint.into(),
            credentials,
            auth_method: None,
            assertion_signer: None,
        }
    }

    /// The IdP identified by `issuer` with token endpoint `token_endpoint` and
    /// client `credentials`.
    ///
    /// Supplying `issuer` binds `private_key_jwt` client assertions to
    /// `aud = issuer` per RFC 10070, verifies that the IdP issuer differs from
    /// the MCP authorization server's issuer, and pins the ID-JAG's `iss` claim
    /// to `issuer`.
    #[must_use]
    pub fn with_issuer(
        issuer: impl Into<String>,
        token_endpoint: impl Into<String>,
        credentials: ClientCredentials,
    ) -> Self {
        Self {
            issuer: Some(issuer.into()),
            token_endpoint: token_endpoint.into(),
            credentials,
            auth_method: None,
            assertion_signer: None,
        }
    }

    /// The configured IdP issuer identifier, when set via
    /// [`with_issuer`](Self::with_issuer).
    #[must_use]
    pub fn issuer(&self) -> Option<&str> {
        self.issuer.as_deref()
    }

    /// Send the client secret in the request body (`client_secret_post`)
    /// rather than an `Authorization: Basic` header, for an IdP that accepts
    /// only that.
    #[must_use]
    pub fn with_secret_in_body(mut self) -> Self {
        self.auth_method = Some(ClientAuthMethod::ClientSecretPost);
        self
    }

    /// Use `method` at the identity provider's token endpoint.
    #[must_use]
    pub fn with_client_auth_method(mut self, method: ClientAuthMethod) -> Self {
        self.auth_method = Some(method);
        self
    }

    /// Authenticate to the identity provider with a `private_key_jwt`
    /// assertion signed by `assertion` (RFC 7523 / RFC 10070).
    #[cfg(feature = "jwt")]
    #[must_use]
    pub fn with_private_key_jwt(
        mut self,
        assertion: super::token_endpoint::ClientAssertion,
    ) -> Self {
        self.assertion_signer = Some(Arc::new(assertion));
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Authenticate to the identity provider with `private_key_jwt` assertions
    /// produced asynchronously by an external [`ClientAssertionSigner`].
    #[must_use]
    pub fn with_client_assertion_signer(mut self, signer: Arc<dyn ClientAssertionSigner>) -> Self {
        self.assertion_signer = Some(signer);
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Resolve this provider's token-endpoint authentication. Uses `issuer` as
    /// the RFC 10070 `aud` when configured, falling back to `token_endpoint`
    /// only when constructed with [`IdentityProvider::new`].
    fn token_auth<'a>(&'a self) -> Result<TokenEndpointAuth<'a>, OAuthClientError> {
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_credentials(&self.credentials));
        let audience = self.issuer.as_deref().unwrap_or(&self.token_endpoint);
        let assertion = self
            .assertion_signer
            .as_deref()
            .map(|signer| (signer, audience));
        TokenEndpointAuth::resolve(method, &self.credentials, assertion)
    }
}

/// A validated ID-JAG issued by the IdP for one authorization server. Wiped
/// from memory when dropped; `Debug` never renders it.
///
/// Structure and claim bindings have been verified against the target
/// authorization server, client, resource, and scopes; cryptographic signature
/// verification belongs to the resource authorization server.
#[derive(Clone)]
pub struct IdJag {
    /// The JWT.
    pub token: Zeroizing<String>,
    /// The scopes the IdP granted, when it said.
    pub scopes: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct IdJagMetaClaims {
    #[serde(default)]
    exp: Option<serde_json::Value>,
    #[serde(default)]
    resource: Option<serde_json::Value>,
}

fn parse_id_jag_meta(token: &str) -> Option<(u64, bool)> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
        return None;
    }
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let claims: IdJagMetaClaims = serde_json::from_slice(&payload).ok()?;
    let exp = claims.exp.as_ref().and_then(crate::numeric_date_floor)?;
    let carries_resource = claims.resource.as_ref().is_some_and(|v| !v.is_null());
    Some((exp, carries_resource))
}

impl std::fmt::Debug for IdJag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdJag")
            .field("scopes", &self.scopes)
            .field("expires_at", &self.expires_at())
            .field("carries_resource", &self.carries_resource())
            .finish_non_exhaustive()
    }
}

impl IdJag {
    /// Expiration time from the validated ID-JAG `exp` claim (Unix epoch
    /// seconds).
    #[must_use]
    pub fn expires_at(&self) -> u64 {
        parse_id_jag_meta(&self.token).map_or(0, |(exp, _)| exp)
    }

    /// Whether this ID-JAG has already expired according to its `exp` claim.
    #[must_use]
    pub fn is_expired(&self) -> bool {
        self.expires_at() <= unix_secs()
    }

    /// Whether the ID-JAG JWT carries its own `resource` claim.
    #[must_use]
    pub fn carries_resource(&self) -> bool {
        parse_id_jag_meta(&self.token).is_some_and(|(_, carries)| carries)
    }

    /// Redeem this ID-JAG once at `discovered`'s authorization server,
    /// consuming it by value so it cannot be accidentally replayed.
    ///
    /// # Errors
    /// As [`EnterpriseAuthorization::redeem_id_jag`].
    pub async fn redeem_id_jag(
        self,
        engine: &EnterpriseAuthorization,
        discovered: &Discovered,
    ) -> Result<TokenSet, OAuthClientError> {
        engine.redeem_id_jag(discovered, self).await
    }
}

/// The Enterprise-Managed Authorization flow for one MCP server. See
/// [the module docs](self).
#[derive(Clone)]
pub struct EnterpriseAuthorization {
    resource: String,
    issuer: String,
    idp: IdentityProvider,
    credentials: ClientCredentials,
    http: reqwest::Client,
    network: crate::NetworkPolicy,
    auth_method: Option<ClientAuthMethod>,
    assertion_signer: Option<Arc<dyn ClientAssertionSigner>>,
    dpop: DpopClientState,
    require_grant_profile: bool,
}

impl std::fmt::Debug for EnterpriseAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnterpriseAuthorization")
            .field(
                "resource",
                &crate::network::sanitize_url_for_debug(&self.resource),
            )
            .field(
                "issuer",
                &crate::network::sanitize_url_for_debug(&self.issuer),
            )
            .field("idp", &self.idp)
            .field("credentials", &self.credentials)
            .field("auth_method", &self.auth_method)
            .field("require_grant_profile", &self.require_grant_profile)
            .finish_non_exhaustive()
    }
}

impl EnterpriseAuthorization {
    /// The flow for the MCP server `resource`, through `idp`, where this
    /// client is `credentials` at the MCP server's authorization server
    /// `issuer` (a registered client, or a Client ID Metadata Document URL as
    /// a public client).
    ///
    /// `issuer` is pinned: a resource whose metadata names another
    /// authorization server is refused with
    /// [`OAuthClientError::IssuerChanged`], before an ID-JAG is requested for
    /// it or the credentials are presented to it.
    ///
    /// Endpoints must be HTTPS on public addresses, as for
    /// [`OAuthClient`](super::OAuthClient); widen with
    /// [`with_network_policy`](Self::with_network_policy).
    ///
    /// # Panics
    /// If the TLS backend can't initialize, which the HTTP client needs.
    #[must_use]
    pub fn new(
        resource: impl Into<String>,
        issuer: impl Into<String>,
        idp: IdentityProvider,
        credentials: ClientCredentials,
    ) -> Self {
        Self::try_new(resource, issuer, idp, credentials).expect("HTTP client initialization")
    }

    /// Fallible counterpart to [`new`](Self::new).
    ///
    /// # Errors
    /// [`OAuthClientError::Discovery`] if HTTP client initialization fails.
    pub fn try_new(
        resource: impl Into<String>,
        issuer: impl Into<String>,
        idp: IdentityProvider,
        credentials: ClientCredentials,
    ) -> Result<Self, OAuthClientError> {
        let network = crate::NetworkPolicy::public_only();
        let http = network
            .http_client()
            .map_err(|e| OAuthClientError::Discovery(format!("http client: {e}")))?;
        Ok(Self {
            resource: resource.into(),
            issuer: issuer.into(),
            idp,
            credentials,
            http,
            network,
            auth_method: None,
            assertion_signer: None,
            dpop: DpopClientState::default(),
            require_grant_profile: true,
        })
    }

    /// Whether [`discover`](Self::discover) requires the MCP authorization
    /// server to advertise [`ID_JAG_PROFILE`] in
    /// `authorization_grant_profiles_supported` (default `true`).
    #[must_use]
    pub fn with_require_grant_profile(mut self, require: bool) -> Self {
        self.require_grant_profile = require;
        self
    }

    /// Use `method` at the MCP authorization server's token endpoint.
    #[must_use]
    pub fn with_client_auth_method(mut self, method: ClientAuthMethod) -> Self {
        self.auth_method = Some(method);
        self
    }

    /// Authenticate to the MCP authorization server with a `private_key_jwt`
    /// assertion signed by `assertion` (RFC 7523 / RFC 10070).
    #[cfg(feature = "jwt")]
    #[must_use]
    pub fn with_private_key_jwt(
        mut self,
        assertion: super::token_endpoint::ClientAssertion,
    ) -> Self {
        self.assertion_signer = Some(Arc::new(assertion));
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Authenticate to the MCP authorization server with `private_key_jwt`
    /// assertions produced asynchronously by an external
    /// [`ClientAssertionSigner`].
    #[must_use]
    pub fn with_client_assertion_signer(mut self, signer: Arc<dyn ClientAssertionSigner>) -> Self {
        self.assertion_signer = Some(signer);
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Control when this flow enables DPoP sender-constraining against the
    /// resource authorization server (default: [`DpopMode::Auto`]).
    #[must_use]
    pub fn with_dpop_mode(mut self, mode: DpopMode) -> Self {
        self.dpop = self.dpop.with_mode(mode);
        self
    }

    /// Supply a persistent or externally backed [`DpopSigner`] for redeeming
    /// ID-JAGs at the resource authorization server.
    #[must_use]
    pub fn with_dpop_signer(mut self, signer: Arc<dyn DpopSigner>) -> Self {
        self.dpop = self.dpop.with_signer(signer);
        self
    }

    /// Resolve the active [`DpopSigner`] for `discovered`, if DPoP applies
    /// under this flow's configured [`DpopMode`] and server metadata.
    ///
    /// # Errors
    /// [`OAuthClientError::Discovery`] or [`OAuthClientError::TokenExchange`]
    /// if DPoP is required/configured with an incompatible algorithm or key
    /// generation fails.
    pub fn dpop_signer_for(
        &self,
        discovered: &Discovered,
    ) -> Result<Option<Arc<dyn DpopSigner>>, OAuthClientError> {
        self.dpop.resolve_signer(discovered)
    }

    fn check_issuer(&self, discovered: &Discovered) -> Result<(), OAuthClientError> {
        if !same_issuer(&self.issuer, &discovered.server.issuer) {
            return Err(OAuthClientError::IssuerChanged {
                expected: self.issuer.clone(),
                discovered: discovered.server.issuer.clone(),
            });
        }
        Ok(())
    }

    fn token_auth<'a>(
        &'a self,
        discovered: &'a Discovered,
    ) -> Result<TokenEndpointAuth<'a>, OAuthClientError> {
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_server(&discovered.server, &self.credentials));
        let assertion = self
            .assertion_signer
            .as_deref()
            .map(|signer| (signer, discovered.server.issuer.as_str()));
        TokenEndpointAuth::resolve(method, &self.credentials, assertion)
    }

    /// Customize the HTTP client (TLS roots, client certs, headers) while
    /// preserving the active [`NetworkPolicy`](crate::NetworkPolicy)'s
    /// redirect, proxy, and DNS defenses.
    ///
    /// # Errors
    /// The HTTP client failing to build under the policy.
    pub fn with_customized_http_client(
        mut self,
        customize: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Self, OAuthClientError> {
        self.http = self
            .network
            .build_http_client(customize)
            .map_err(|e| OAuthClientError::Discovery(format!("http client: {e}")))?;
        Ok(self)
    }

    /// Reach endpoints under `policy` instead.
    ///
    /// Builds a fresh HTTP client, so set the policy first: a client set
    /// earlier (`with_customized_http_client`) is replaced.
    ///
    /// # Errors
    /// The HTTP client failing to build under the policy.
    pub fn with_network_policy(
        mut self,
        policy: crate::NetworkPolicy,
    ) -> Result<Self, OAuthClientError> {
        self.http = policy
            .http_client()
            .map_err(|e| OAuthClientError::Discovery(format!("http client: {e}")))?;
        self.network = policy;
        Ok(self)
    }

    /// The MCP server this flow authorizes for.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Discover the MCP server's authorization server (from the 401
    /// challenge's `resource_metadata` when given), and check that it
    /// accepts ID-JAGs (unless disabled via
    /// [`with_require_grant_profile`](Self::with_require_grant_profile)).
    ///
    /// # Errors
    /// Discovery failures, or [`OAuthClientError::Discovery`] when the
    /// authorization server does not advertise [`ID_JAG_PROFILE`].
    pub async fn discover(
        &self,
        challenge: Option<&BearerChallenge>,
    ) -> Result<Discovered, OAuthClientError> {
        let discovered = discover_with_policy(
            &self.http,
            &self.resource,
            &self.issuer,
            challenge,
            &self.network,
        )
        .await?;
        if self.require_grant_profile && !accepts_id_jag(&discovered.server) {
            return Err(OAuthClientError::Discovery(format!(
                "authorization server {} does not accept ID-JAGs \
                 (no {ID_JAG_PROFILE} in authorization_grant_profiles_supported)",
                discovered.server.issuer
            )));
        }
        Ok(discovered)
    }

    /// Exchange `assertion` at the IdP for a validated ID-JAG for
    /// `discovered`'s authorization server, asking for `scopes` (RFC 8693).
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`] when `discovered` does not match
    /// this flow's pinned issuer; [`OAuthClientError::Discovery`] when the IdP
    /// issuer equals the resource AS issuer or the AS lacks the JWT bearer
    /// grant; [`OAuthClientError::Registration`] on empty client IDs;
    /// [`OAuthClientError::TokenExchange`] when the IdP refuses or returns an
    /// invalid/mismatched ID-JAG.
    pub async fn request_id_jag(
        &self,
        discovered: &Discovered,
        assertion: &IdentityAssertion,
        scopes: &[String],
    ) -> Result<IdJag, OAuthClientError> {
        self.check_issuer(discovered)?;
        if self.idp.credentials.client_id.trim().is_empty()
            || self.credentials.client_id.trim().is_empty()
        {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        if assertion.token.trim().is_empty() {
            return Err(OAuthClientError::TokenExchange(
                "identity assertion must not be empty".into(),
            ));
        }
        if let Some(idp_issuer) = &self.idp.issuer {
            require_issuer_url(idp_issuer, "the IdP issuer")?;
            self.network
                .validate_url(idp_issuer)
                .map_err(OAuthClientError::Discovery)?;
            if same_issuer(idp_issuer, &self.issuer)
                || same_issuer(idp_issuer, &discovered.server.issuer)
            {
                return Err(OAuthClientError::Discovery(
                    "IdP and resource authorization server issuers must differ".into(),
                ));
            }
        }
        let requested_set: HashSet<&str> = scopes.iter().map(String::as_str).collect();
        if requested_set.len() != scopes.len() || scopes.iter().any(|s| !is_scope_token(s)) {
            return Err(OAuthClientError::TokenExchange(
                "requested scopes must be distinct valid OAuth scope tokens".into(),
            ));
        }
        // An ID-JAG is only worth having if the authorization server takes
        // the JWT bearer grant it's presented with: don't have the identity
        // provider mint one that goes nowhere.
        require_grant(&discovered.server, JWT_BEARER_GRANT)?;
        let scope = scopes.join(" ");
        let mut form = vec![
            ("grant_type", TOKEN_EXCHANGE_GRANT),
            ("requested_token_type", ID_JAG_TOKEN_TYPE),
            // "MUST be the issuer identifier of the Resource Authorization Server"
            ("audience", discovered.server.issuer.as_str()),
            // "if set, MUST be the Resource Identifier of the MCP Server"
            ("resource", discovered.resource.resource.as_str()),
            ("subject_token", assertion.token.as_str()),
            ("subject_token_type", assertion.kind.token_type()),
        ];
        if !scope.is_empty() {
            form.push(("scope", &scope));
        }
        let auth = self.idp.token_auth()?;
        let response: IdJagResponse = self
            .post_form(
                &self.idp.token_endpoint,
                "the IdP token endpoint",
                &self.idp.credentials,
                auth,
                form,
                None,
            )
            .await?;
        validate_id_jag_response(
            response,
            self.idp.issuer.as_deref(),
            &discovered.server.issuer,
            &discovered.resource.resource,
            &self.credentials.client_id,
            &requested_set,
        )
    }

    /// Present `id_jag` at `discovered`'s authorization server for an access
    /// token (RFC 7523 JWT bearer grant). Prefer
    /// [`redeem_id_jag`](Self::redeem_id_jag) to consume the single-use ID-JAG
    /// by value.
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`], [`OAuthClientError::Discovery`],
    /// or [`OAuthClientError::TokenExchange`] when the ID-JAG has expired or
    /// the authorization server refuses the grant.
    pub async fn exchange_id_jag(
        &self,
        discovered: &Discovered,
        id_jag: &IdJag,
    ) -> Result<TokenSet, OAuthClientError> {
        self.exchange_id_jag_inner(discovered, id_jag).await
    }

    /// Redeem `id_jag` once at `discovered`'s authorization server, consuming
    /// it by value so it cannot be accidentally replayed.
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`], [`OAuthClientError::Discovery`],
    /// or [`OAuthClientError::TokenExchange`] when the ID-JAG has expired or
    /// the authorization server refuses the grant.
    pub async fn redeem_id_jag(
        &self,
        discovered: &Discovered,
        id_jag: IdJag,
    ) -> Result<TokenSet, OAuthClientError> {
        self.exchange_id_jag_inner(discovered, &id_jag).await
    }

    async fn exchange_id_jag_inner(
        &self,
        discovered: &Discovered,
        id_jag: &IdJag,
    ) -> Result<TokenSet, OAuthClientError> {
        self.check_issuer(discovered)?;
        if self.credentials.client_id.trim().is_empty() {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        if id_jag.is_expired() {
            return Err(OAuthClientError::TokenExchange(
                "ID-JAG expired before redemption".into(),
            ));
        }
        require_grant(&discovered.server, JWT_BEARER_GRANT)?;
        // When the signed ID-JAG already carries a `resource` claim, omit the
        // duplicate `resource` form parameter so repeating it cannot undo IdP
        // narrowing; include it only when the ID-JAG omitted `resource`.
        let mut form = vec![
            ("grant_type", JWT_BEARER_GRANT),
            ("assertion", id_jag.token.as_str()),
        ];
        if !id_jag.carries_resource() {
            form.push(("resource", discovered.resource.resource.as_str()));
        }
        let dpop_signer = self.dpop.resolve_signer(discovered)?;
        let dpop_jkt = dpop_signer.as_ref().map(|signer| signer.thumbprint());
        let dpop_ctx = dpop_signer.as_deref().map(|signer| DpopRequestContext {
            signer,
            nonces: self.dpop.nonces(),
        });
        let auth = self.token_auth(discovered)?;
        let response: ResourceAsTokenResponse = self
            .post_form(
                &discovered.server.token_endpoint,
                "the token endpoint",
                &self.credentials,
                auth,
                form,
                dpop_ctx,
            )
            .await?;
        validate_resource_as_response(
            response,
            &discovered.resource.resource,
            id_jag.scopes.as_deref().unwrap_or_default(),
            dpop_jkt.as_deref(),
            self.dpop.is_required(discovered),
        )
    }

    /// The whole flow: discover, exchange `assertion` for an ID-JAG, and
    /// redeem the ID-JAG for an access token. The scopes are the challenge's,
    /// else the server's advertised minimum, as for the authorization-code
    /// flow.
    ///
    /// # Errors
    /// As [`discover`](Self::discover), [`request_id_jag`](Self::request_id_jag)
    /// and [`redeem_id_jag`](Self::redeem_id_jag).
    pub async fn authorize(
        &self,
        assertion: &IdentityAssertion,
        challenge: Option<&BearerChallenge>,
    ) -> Result<TokenSet, OAuthClientError> {
        let discovered = self.discover(challenge).await?;
        let scopes = super::OAuthClient::select_scopes(challenge, &discovered);
        let id_jag = self.request_id_jag(&discovered, assertion, &scopes).await?;
        self.redeem_id_jag(&discovered, id_jag).await
    }

    /// Run the full flow requesting explicit `scopes` (for example,
    /// [`OAuthClient::step_up_scopes`](super::OAuthClient::step_up_scopes) on
    /// a `403 insufficient_scope` challenge so previously granted scopes are
    /// preserved).
    ///
    /// # Errors
    /// As [`discover`](Self::discover), [`request_id_jag`](Self::request_id_jag)
    /// and [`redeem_id_jag`](Self::redeem_id_jag).
    pub async fn authorize_with_scopes(
        &self,
        assertion: &IdentityAssertion,
        challenge: Option<&BearerChallenge>,
        scopes: &[String],
    ) -> Result<TokenSet, OAuthClientError> {
        let discovered = self.discover(challenge).await?;
        let id_jag = self.request_id_jag(&discovered, assertion, scopes).await?;
        self.redeem_id_jag(&discovered, id_jag).await
    }

    /// POST `form` to `endpoint`, authenticated as `credentials`.
    async fn post_form<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        what: &str,
        credentials: &ClientCredentials,
        auth: TokenEndpointAuth<'_>,
        form: Vec<(&str, &str)>,
        dpop: Option<DpopRequestContext<'_>>,
    ) -> Result<T, OAuthClientError> {
        post_form_with_dpop(
            &self.http,
            &self.network,
            endpoint,
            what,
            credentials,
            auth,
            form,
            dpop,
        )
        .await
    }
}

/// Whether `server` advertises the ID-JAG grant profile.
#[must_use]
pub fn accepts_id_jag(server: &AuthorizationServerMetadata) -> bool {
    server
        .authorization_grant_profiles_supported
        .as_ref()
        .is_some_and(|profiles| profiles.iter().any(|p| p == ID_JAG_PROFILE))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrList {
    Single(String),
    Multiple(Vec<String>),
}

impl StringOrList {
    fn is_exact(&self, expected: &str) -> bool {
        match self {
            Self::Single(value) => value == expected,
            Self::Multiple(values) => values.as_slice() == [expected],
        }
    }

    /// Distinguishes an omitted JSON field (`None` via `serde(default)`) from
    /// an explicit `null` (which is rejected).
    fn deserialize_present<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Self>, D::Error> {
        Self::deserialize(deserializer).map(Some)
    }
}

#[derive(Deserialize)]
struct IdJagHeader {
    alg: String,
    #[serde(default)]
    typ: Option<String>,
}

#[derive(Deserialize)]
struct IdJagClaims {
    iss: String,
    sub: String,
    aud: StringOrList,
    client_id: String,
    jti: String,
    exp: serde_json::Value,
    iat: serde_json::Value,
    #[serde(default, deserialize_with = "StringOrList::deserialize_present")]
    resource: Option<StringOrList>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    authorization_details: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct IdJagResponse {
    access_token: Zeroizing<String>,
    #[serde(default)]
    issued_token_type: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default, deserialize_with = "StringOrList::deserialize_present")]
    resource: Option<StringOrList>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    refresh_token: Option<Zeroizing<String>>,
    #[serde(default)]
    authorization_details: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct ResourceAsTokenResponse {
    access_token: Zeroizing<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default, deserialize_with = "StringOrList::deserialize_present")]
    resource: Option<StringOrList>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    refresh_token: Option<Zeroizing<String>>,
    #[serde(default)]
    authorization_details: Option<Vec<serde_json::Value>>,
}

fn validate_id_jag_response(
    response: IdJagResponse,
    expected_idp_issuer: Option<&str>,
    expected_as_issuer: &str,
    expected_resource: &str,
    expected_client_id: &str,
    requested_scopes: &HashSet<&str>,
) -> Result<IdJag, OAuthClientError> {
    let invalid = |msg: &str| OAuthClientError::TokenExchange(msg.to_owned());

    if response.issued_token_type.as_deref() != Some(ID_JAG_TOKEN_TYPE) {
        return Err(OAuthClientError::TokenExchange(format!(
            "the IdP issued `{}`, not an ID-JAG",
            response
                .issued_token_type
                .as_deref()
                .unwrap_or("an untyped token")
        )));
    }
    if response.token_type.as_deref() != Some("N_A") {
        return Err(invalid("ID-JAG token_type must be `N_A`"));
    }
    if response.refresh_token.is_some() {
        return Err(invalid("ID-JAG response must not contain a refresh_token"));
    }
    if response
        .authorization_details
        .as_ref()
        .is_some_and(|details| !details.is_empty())
    {
        return Err(invalid("authorization_details is not supported"));
    }

    let mut parts = response.access_token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("ID-JAG must be a compact 3-part signed JWT"));
    };
    if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
        return Err(invalid("ID-JAG contains an empty JWT segment"));
    }
    let decode = |segment: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(segment)
            .map_err(|_| invalid("malformed base64url encoding in ID-JAG"))
    };
    let _sig = decode(sig_b64)?;
    let header_bytes = decode(header_b64)?;
    let payload_bytes = decode(payload_b64)?;

    let header: IdJagHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| invalid("malformed ID-JAG header"))?;
    let claims: IdJagClaims =
        serde_json::from_slice(&payload_bytes).map_err(|_| invalid("malformed ID-JAG claims"))?;

    if claims
        .authorization_details
        .as_ref()
        .is_some_and(|details| !details.is_empty())
    {
        return Err(invalid("authorization_details is not supported"));
    }
    if header.alg.trim().is_empty() || header.alg.eq_ignore_ascii_case("none") {
        return Err(invalid(
            "ID-JAG header must use a non-`none` signing algorithm",
        ));
    }
    if header.typ.as_deref() != Some(ID_JAG_JWT_TYP) {
        return Err(invalid("ID-JAG header `typ` must be `oauth-id-jag+jwt`"));
    }
    if claims.iss.trim().is_empty() {
        return Err(invalid("ID-JAG `iss` claim must not be empty"));
    }
    match expected_idp_issuer {
        Some(expected_idp) if claims.iss != expected_idp => {
            return Err(invalid(
                "ID-JAG `iss` does not match the configured IdP issuer",
            ));
        }
        None if same_issuer(&claims.iss, expected_as_issuer) => {
            return Err(invalid(
                "ID-JAG `iss` must not match the resource authorization server issuer",
            ));
        }
        _ => {}
    }
    if !claims.aud.is_exact(expected_as_issuer) {
        return Err(invalid(
            "ID-JAG `aud` does not match the resource authorization server issuer",
        ));
    }
    if claims.client_id != expected_client_id {
        return Err(invalid("ID-JAG `client_id` does not match this client"));
    }
    if claims.sub.trim().is_empty() || claims.jti.trim().is_empty() {
        return Err(invalid("ID-JAG `sub` and `jti` claims must not be empty"));
    }
    let exp = crate::numeric_date_floor(&claims.exp)
        .ok_or_else(|| invalid("ID-JAG `exp` claim must be a valid NumericDate"))?;
    let iat = crate::numeric_date_floor(&claims.iat)
        .ok_or_else(|| invalid("ID-JAG `iat` claim must be a valid NumericDate"))?;
    let now = unix_secs();
    if exp <= now || iat > now.saturating_add(60) {
        return Err(invalid("ID-JAG is expired or issued in the future"));
    }
    if [&claims.resource, &response.resource]
        .into_iter()
        .any(|resource| {
            resource
                .as_ref()
                .is_some_and(|r| !r.is_exact(expected_resource))
        })
    {
        return Err(invalid("ID-JAG `resource` does not match the MCP server"));
    }

    let (granted_set, granted_vec) = match claims.scope.as_deref() {
        Some(scope) => {
            let parsed = parse_scope(scope)
                .ok_or_else(|| invalid("malformed or duplicate scope in ID-JAG"))?;
            let vec = scope.split(' ').map(str::to_owned).collect();
            (parsed, Some(vec))
        }
        None if requested_scopes.is_empty() => (HashSet::new(), None),
        None => {
            return Err(invalid("ID-JAG is missing requested scope authorization"));
        }
    };
    if !requested_scopes.is_empty() && !granted_set.is_subset(requested_scopes) {
        return Err(invalid("ID-JAG scope exceeds the requested scopes"));
    }
    match response.scope.as_deref() {
        Some(scope)
            if parse_scope(scope)
                .ok_or_else(|| invalid("malformed or duplicate scope in ID-JAG"))?
                != granted_set =>
        {
            return Err(invalid("response scope differs from ID-JAG scope"));
        }
        None if !requested_scopes.is_empty() && granted_set != *requested_scopes => {
            return Err(invalid("response omitted narrowed ID-JAG scope"));
        }
        _ => {}
    }

    Ok(IdJag {
        token: response.access_token,
        scopes: granted_vec,
    })
}

fn validate_resource_as_response(
    response: ResourceAsTokenResponse,
    expected_resource: &str,
    fallback_scopes: &[String],
    dpop_jkt: Option<&str>,
    dpop_required: bool,
) -> Result<TokenSet, OAuthClientError> {
    let invalid = |msg: &str| OAuthClientError::TokenExchange(msg.to_owned());

    if response
        .authorization_details
        .as_ref()
        .is_some_and(|details| !details.is_empty())
    {
        return Err(invalid("authorization_details is not supported"));
    }
    if response.refresh_token.is_some() {
        return Err(invalid(
            "enterprise access token response must not include a refresh_token",
        ));
    }
    if response.expires_in == Some(0) {
        return Err(invalid(
            "enterprise access token response has a zero expires_in lifetime",
        ));
    }
    if response
        .resource
        .as_ref()
        .is_some_and(|r| !r.is_exact(expected_resource))
    {
        return Err(invalid(
            "access token response `resource` does not match the MCP server",
        ));
    }
    if let Some(scope) = response.scope.as_deref()
        && parse_scope(scope).is_none()
    {
        return Err(invalid(
            "malformed or duplicate scope in access token response",
        ));
    }
    let token_response = TokenResponse {
        access_token: response.access_token,
        token_type: response.token_type,
        issued_token_type: None,
        refresh_token: None,
        expires_in: response.expires_in,
        scope: response.scope,
    };
    token_response.into_token_set_for_dpop(fallback_scopes, dpop_jkt, dpop_required)
}

fn parse_scope(scope: &str) -> Option<HashSet<&str>> {
    let parts: Vec<&str> = scope.split(' ').collect();
    let set: HashSet<&str> = parts.iter().copied().collect();
    (set.len() == parts.len() && set.iter().all(|s| is_scope_token(s))).then_some(set)
}

fn is_scope_token(scope: &str) -> bool {
    !scope.is_empty()
        && scope
            .bytes()
            .all(|b| matches!(b, b'!' | b'#'..=b'[' | b']'..=b'~'))
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
