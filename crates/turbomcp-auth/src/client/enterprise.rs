//! Enterprise-Managed Authorization (`io.modelcontextprotocol/enterprise-managed-authorization`,
//! SEP-990): the organization's identity provider decides which MCP servers
//! an employee may use, and the client never sends the user through the MCP
//! server's own authorization screen.
//!
//! The client already holds an identity assertion from the user's SSO login
//! (an OpenID ID Token, or a SAML assertion). [`EnterpriseAuthorization`]
//! turns it into an access token for one MCP server in two exchanges:
//!
//! 1. **Token exchange at the IdP** (RFC 8693): the assertion for an
//!    *Identity Assertion JWT Authorization Grant*, an ID-JAG, issued for the
//!    MCP server's authorization server. The IdP evaluates its policy here; a
//!    user who may not use the server gets no ID-JAG.
//! 2. **JWT bearer grant at the MCP authorization server** (RFC 7523): the
//!    ID-JAG for an access token, audience-restricted to the MCP server.
//!
//! Discovery is the MCP server's own (RFC 9728, then RFC 8414), and the
//! authorization server must advertise the ID-JAG profile
//! (`authorization_grant_profiles_supported` containing
//! [`ID_JAG_PROFILE`]) or the flow is refused before anything is sent.
//! Every endpoint passes the same [`NetworkPolicy`](crate::NetworkPolicy)
//! and HTTPS checks as the authorization-code flow.

use zeroize::Zeroizing;

use super::OAuthClientError;
use super::TokenSet;
use super::challenge::BearerChallenge;
use super::discovery::{AuthorizationServerMetadata, discover_with_policy};
use super::flow::Discovered;
use super::registration::ClientCredentials;
use super::token_endpoint::{
    ClientAuthMethod, TokenEndpointAuth, TokenResponse, post_form, require_grant, split_scopes,
};

/// The extension's identifier, declared in the client's capabilities.
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/enterprise-managed-authorization";

/// The grant profile an authorization server advertises when it accepts
/// ID-JAGs.
pub const ID_JAG_PROFILE: &str = "urn:ietf:params:oauth:grant-profile:id-jag";

const TOKEN_EXCHANGE_GRANT: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ID_JAG_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:id-jag";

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

/// The organization's identity provider: its token endpoint, and the
/// client's credentials there (the ones it uses for the SSO login).
#[derive(Clone, Debug)]
pub struct IdentityProvider {
    token_endpoint: String,
    credentials: ClientCredentials,
    auth_method: Option<ClientAuthMethod>,
    #[cfg(feature = "jwt")]
    assertion: Option<super::token_endpoint::ClientAssertion>,
}

impl IdentityProvider {
    /// The IdP whose token endpoint is `token_endpoint`, where this client is
    /// `credentials`. "If the IdP requires client authentication when the
    /// MCP Client performs OpenID Connect for single sign-on, then client
    /// authentication of the Token Exchange request is also required": give
    /// the secret here if the login used one.
    #[must_use]
    pub fn new(token_endpoint: impl Into<String>, credentials: ClientCredentials) -> Self {
        Self {
            token_endpoint: token_endpoint.into(),
            credentials,
            auth_method: None,
            #[cfg(feature = "jwt")]
            assertion: None,
        }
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
    /// assertion signed by `assertion` (RFC 7523).
    #[cfg(feature = "jwt")]
    #[must_use]
    pub fn with_private_key_jwt(
        mut self,
        assertion: super::token_endpoint::ClientAssertion,
    ) -> Self {
        self.assertion = Some(assertion);
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Resolve this provider's token-endpoint authentication. The IdP has no
    /// MCP discovery document, so its token endpoint is the assertion
    /// audience and the credentials' recorded method is the default.
    fn token_auth<'a>(
        &'a self,
        audience: &'a str,
    ) -> Result<TokenEndpointAuth<'a>, OAuthClientError> {
        #[cfg(not(feature = "jwt"))]
        let _ = audience;
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_credentials(&self.credentials));
        #[cfg(feature = "jwt")]
        let assertion = self
            .assertion
            .as_ref()
            .map(|assertion| (assertion, audience));
        #[cfg(not(feature = "jwt"))]
        let assertion = None;
        TokenEndpointAuth::resolve(method, &self.credentials, assertion)
    }
}

/// An ID-JAG, issued by the IdP for one authorization server. Wiped from
/// memory when dropped; `Debug` never renders it.
#[derive(Clone)]
pub struct IdJag {
    /// The JWT.
    pub token: Zeroizing<String>,
    /// The scopes the IdP granted, when it said.
    pub scopes: Option<Vec<String>>,
}

impl std::fmt::Debug for IdJag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdJag")
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// The Enterprise-Managed Authorization flow for one MCP server. See
/// [the module docs](self).
#[derive(Clone, Debug)]
pub struct EnterpriseAuthorization {
    resource: String,
    issuer: String,
    idp: IdentityProvider,
    credentials: ClientCredentials,
    http: reqwest::Client,
    network: crate::NetworkPolicy,
    auth_method: Option<ClientAuthMethod>,
    #[cfg(feature = "jwt")]
    assertion: Option<super::token_endpoint::ClientAssertion>,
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
            #[cfg(feature = "jwt")]
            assertion: None,
        })
    }

    /// Use `method` at the MCP authorization server's token endpoint.
    #[must_use]
    pub fn with_client_auth_method(mut self, method: ClientAuthMethod) -> Self {
        self.auth_method = Some(method);
        self
    }

    /// Authenticate to the MCP authorization server with a `private_key_jwt`
    /// assertion signed by `assertion` (RFC 7523).
    #[cfg(feature = "jwt")]
    #[must_use]
    pub fn with_private_key_jwt(
        mut self,
        assertion: super::token_endpoint::ClientAssertion,
    ) -> Self {
        self.assertion = Some(assertion);
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    fn token_auth<'a>(
        &'a self,
        discovered: &'a Discovered,
    ) -> Result<TokenEndpointAuth<'a>, OAuthClientError> {
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_server(&discovered.server, &self.credentials));
        #[cfg(feature = "jwt")]
        let assertion = self
            .assertion
            .as_ref()
            .map(|assertion| (assertion, discovered.server.issuer.as_str()));
        #[cfg(not(feature = "jwt"))]
        let assertion = None;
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
    /// accepts ID-JAGs.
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
        if !accepts_id_jag(&discovered.server) {
            return Err(OAuthClientError::Discovery(format!(
                "authorization server {} does not accept ID-JAGs \
                 (no {ID_JAG_PROFILE} in authorization_grant_profiles_supported)",
                discovered.server.issuer
            )));
        }
        Ok(discovered)
    }

    /// Exchange `assertion` at the IdP for an ID-JAG for `discovered`'s
    /// authorization server, asking for `scopes` (RFC 8693).
    ///
    /// # Errors
    /// [`OAuthClientError::Discovery`] when the authorization server lists
    /// its grant types without the JWT bearer grant (checked before the IdP
    /// is asked); [`OAuthClientError::TokenExchange`] when the IdP refuses
    /// (its policy said no, or the assertion is stale) or answers with
    /// something other than an ID-JAG.
    pub async fn request_id_jag(
        &self,
        discovered: &Discovered,
        assertion: &IdentityAssertion,
        scopes: &[String],
    ) -> Result<IdJag, OAuthClientError> {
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
        let auth = self.idp.token_auth(&self.idp.token_endpoint)?;
        let response: TokenResponse = self
            .post_form(
                &self.idp.token_endpoint,
                "the IdP token endpoint",
                &self.idp.credentials,
                auth,
                form,
            )
            .await?;
        if response.issued_token_type.as_deref() != Some(ID_JAG_TOKEN_TYPE) {
            return Err(OAuthClientError::TokenExchange(format!(
                "the IdP issued `{}`, not an ID-JAG",
                response
                    .issued_token_type
                    .as_deref()
                    .unwrap_or("an untyped token")
            )));
        }
        Ok(IdJag {
            token: response.access_token,
            scopes: response.scope.map(|s| split_scopes(&s)),
        })
    }

    /// Present `id_jag` at `discovered`'s authorization server for an access
    /// token (RFC 7523 JWT bearer grant).
    ///
    /// # Errors
    /// [`OAuthClientError::TokenExchange`] when the authorization server
    /// refuses the grant.
    pub async fn exchange_id_jag(
        &self,
        discovered: &Discovered,
        id_jag: &IdJag,
    ) -> Result<TokenSet, OAuthClientError> {
        require_grant(&discovered.server, JWT_BEARER_GRANT)?;
        let form = vec![
            ("grant_type", JWT_BEARER_GRANT),
            ("assertion", id_jag.token.as_str()),
            ("resource", discovered.resource.resource.as_str()),
        ];
        let auth = self.token_auth(discovered)?;
        let response: TokenResponse = self
            .post_form(
                &discovered.server.token_endpoint,
                "the token endpoint",
                &self.credentials,
                auth,
                form,
            )
            .await?;
        response.into_token_set(id_jag.scopes.as_deref().unwrap_or_default())
    }

    /// The whole flow: discover, exchange `assertion` for an ID-JAG, and the
    /// ID-JAG for an access token. The scopes are the challenge's, else the
    /// server's advertised minimum, as for the authorization-code flow.
    ///
    /// # Errors
    /// As [`discover`](Self::discover), [`request_id_jag`](Self::request_id_jag)
    /// and [`exchange_id_jag`](Self::exchange_id_jag).
    pub async fn authorize(
        &self,
        assertion: &IdentityAssertion,
        challenge: Option<&BearerChallenge>,
    ) -> Result<TokenSet, OAuthClientError> {
        let discovered = self.discover(challenge).await?;
        let scopes = super::OAuthClient::select_scopes(challenge, &discovered);
        let id_jag = self.request_id_jag(&discovered, assertion, &scopes).await?;
        self.exchange_id_jag(&discovered, &id_jag).await
    }

    /// POST `form` to `endpoint`, authenticated as `credentials`.
    async fn post_form<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        what: &str,
        credentials: &ClientCredentials,
        auth: TokenEndpointAuth<'_>,
        form: Vec<(&str, &str)>,
    ) -> Result<T, OAuthClientError> {
        post_form(
            &self.http,
            &self.network,
            endpoint,
            what,
            credentials,
            auth,
            form,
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
