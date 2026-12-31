//! Authorization with no user in the loop: a service calling an MCP server as
//! itself (the client credentials grant, RFC 6749 §4.4), or on behalf of the
//! user it is serving (token exchange, RFC 8693).
//!
//! Both start from the MCP server's own discovery (RFC 9728, then RFC 8414)
//! and ask for a token bound to it with the `resource` parameter (RFC 8707),
//! as the MCP authorization specification requires of every token request.
//! Every endpoint passes the same [`NetworkPolicy`](crate::NetworkPolicy)
//! and HTTPS checks as the authorization-code flow.
//!
//! Token exchange is what lets a gateway act for its caller without passing
//! the caller's token on, which the specification forbids ("MUST NOT pass
//! through the token it received from the MCP client"): the gateway presents
//! the caller's token to the authorization server as the `subject_token`,
//! and gets back a token issued for the upstream server. Whether that is
//! allowed for which callers, and with which scopes, is the authorization
//! server's policy.

use std::sync::Arc;

use zeroize::Zeroizing;

use super::challenge::BearerChallenge;
use super::discovery::{discover_with_policy, same_issuer};
use super::dpop::{DpopClientState, DpopMode, DpopSigner};
use super::flow::Discovered;
use super::registration::ClientCredentials;
use super::token_endpoint::{
    ClientAssertionSigner, ClientAuthMethod, DpopRequestContext, TokenEndpointAuth, TokenResponse,
    post_form_with_dpop, require_grant,
};
use super::{OAuthClientError, TokenSet};

/// The extension's identifier, declared in client/server capabilities
/// (`io.modelcontextprotocol/oauth-client-credentials`, SEP-1046).
pub const EXTENSION_ID: &str = "io.modelcontextprotocol/oauth-client-credentials";

const CLIENT_CREDENTIALS_GRANT: &str = "client_credentials";
const TOKEN_EXCHANGE_GRANT: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";

/// Machine-to-machine authorization for one MCP server. See
/// [the module docs](self).
#[derive(Clone)]
pub struct MachineAuthorization {
    resource: String,
    issuer: String,
    credentials: ClientCredentials,
    http: reqwest::Client,
    network: crate::NetworkPolicy,
    /// The token-endpoint method to use instead of deriving one.
    auth_method: Option<ClientAuthMethod>,
    /// Authenticate with a signed assertion rather than the secret.
    assertion_signer: Option<Arc<dyn ClientAssertionSigner>>,
    /// DPoP mode, optional caller-supplied signer, per-issuer ephemeral keys,
    /// and origin-keyed AS nonce cache (RFC 9449).
    dpop: DpopClientState,
}

impl std::fmt::Debug for MachineAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineAuthorization")
            .field(
                "resource",
                &crate::network::sanitize_url_for_debug(&self.resource),
            )
            .field(
                "issuer",
                &crate::network::sanitize_url_for_debug(&self.issuer),
            )
            .field("credentials", &self.credentials)
            .field("auth_method", &self.auth_method)
            .finish_non_exhaustive()
    }
}

impl MachineAuthorization {
    /// Authorization for the MCP server `resource`, as the confidential
    /// client `credentials` at the authorization server `issuer` (both grants
    /// authenticate the client, so it needs a secret).
    ///
    /// `issuer` is the server that issued `credentials`, and the only one
    /// they are sent to: a resource whose metadata names another is refused
    /// with [`OAuthClientError::IssuerChanged`] rather than handed the secret
    /// (and, for [`exchange`](Self::exchange), the caller's token).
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
        credentials: ClientCredentials,
    ) -> Self {
        Self::try_new(resource, issuer, credentials).expect("HTTP client initialization")
    }

    /// Fallible counterpart to [`new`](Self::new).
    ///
    /// # Errors
    /// [`OAuthClientError::Discovery`] if HTTP client initialization fails.
    pub fn try_new(
        resource: impl Into<String>,
        issuer: impl Into<String>,
        credentials: ClientCredentials,
    ) -> Result<Self, OAuthClientError> {
        let network = crate::NetworkPolicy::public_only();
        let http = network
            .http_client()
            .map_err(|e| OAuthClientError::Discovery(format!("http client: {e}")))?;
        Ok(Self {
            resource: resource.into(),
            issuer: issuer.into(),
            credentials,
            http,
            network,
            auth_method: None,
            assertion_signer: None,
            dpop: DpopClientState::default(),
        })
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

    /// Authenticate with `private_key_jwt` (RFC 7523): each token request
    /// carries a fresh assertion signed with `assertion`'s key, and no
    /// client secret is needed or sent.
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

    /// Authenticate with `private_key_jwt` assertions produced asynchronously
    /// by an external [`ClientAssertionSigner`] (KMS, Vault Transit, or HSM).
    #[must_use]
    pub fn with_client_assertion_signer(mut self, signer: Arc<dyn ClientAssertionSigner>) -> Self {
        self.assertion_signer = Some(signer);
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Control when this flow enables DPoP sender-constraining (default:
    /// [`DpopMode::Auto`]).
    #[must_use]
    pub fn with_dpop_mode(mut self, mode: DpopMode) -> Self {
        self.dpop = self.dpop.with_mode(mode);
        self
    }

    /// Supply a persistent or externally backed [`DpopSigner`] instead of an
    /// ephemeral in-memory key pair.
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

    /// Use `method` at the token endpoint instead of deriving one from the
    /// credentials and the authorization server's metadata. `private_key_jwt`
    /// also requires [`with_private_key_jwt`](Self::with_private_key_jwt) or
    /// [`with_client_assertion_signer`](Self::with_client_assertion_signer).
    #[must_use]
    pub fn with_client_auth_method(mut self, method: ClientAuthMethod) -> Self {
        self.auth_method = Some(method);
        self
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

    /// The MCP server this authorizes for.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Discover the MCP server's authorization server (from the 401
    /// challenge's `resource_metadata` when given).
    ///
    /// # Errors
    /// Discovery failures.
    pub async fn discover(
        &self,
        challenge: Option<&BearerChallenge>,
    ) -> Result<Discovered, OAuthClientError> {
        discover_with_policy(
            &self.http,
            &self.resource,
            &self.issuer,
            challenge,
            &self.network,
        )
        .await
    }

    /// A token for this client itself, with `scopes` (RFC 6749 §4.4).
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`] when `discovered` belongs to a
    /// different authorization server than this flow's pinned issuer;
    /// [`OAuthClientError::Discovery`] when the client has no secret or the
    /// authorization server doesn't offer the grant;
    /// [`OAuthClientError::TokenExchange`] when it refuses the request.
    pub async fn client_credentials(
        &self,
        discovered: &Discovered,
        scopes: &[String],
    ) -> Result<TokenSet, OAuthClientError> {
        self.check_issuer(discovered)?;
        if self.credentials.client_id.trim().is_empty() {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        self.require_client_authentication(discovered, CLIENT_CREDENTIALS_GRANT)?;
        require_grant(&discovered.server, CLIENT_CREDENTIALS_GRANT)?;
        let dpop_signer = self.dpop.resolve_signer(discovered)?;
        let dpop_jkt = dpop_signer.as_ref().map(|signer| signer.thumbprint());
        let dpop_ctx = dpop_signer.as_deref().map(|signer| DpopRequestContext {
            signer,
            nonces: self.dpop.nonces(),
        });
        let scope = scopes.join(" ");
        let mut form = vec![
            ("grant_type", CLIENT_CREDENTIALS_GRANT),
            ("resource", discovered.resource.resource.as_str()),
        ];
        if !scope.is_empty() {
            form.push(("scope", &scope));
        }
        let response: TokenResponse = self.post_form(discovered, form, dpop_ctx).await?;
        response.into_token_set_for_dpop(
            scopes,
            dpop_jkt.as_deref(),
            self.dpop.is_required(discovered),
        )
    }

    /// A token for the MCP server in exchange for `subject_token`, an access
    /// token the authorization server issued to a user this client serves,
    /// with `scopes` (RFC 8693).
    ///
    /// # Errors
    /// As [`client_credentials`](Self::client_credentials), and
    /// [`OAuthClientError::TokenExchange`] when the answer isn't an access
    /// token.
    pub async fn exchange(
        &self,
        discovered: &Discovered,
        subject_token: &Zeroizing<String>,
        scopes: &[String],
    ) -> Result<TokenSet, OAuthClientError> {
        self.check_issuer(discovered)?;
        if self.credentials.client_id.trim().is_empty() {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        self.require_client_authentication(discovered, TOKEN_EXCHANGE_GRANT)?;
        require_grant(&discovered.server, TOKEN_EXCHANGE_GRANT)?;
        let dpop_signer = self.dpop.resolve_signer(discovered)?;
        let dpop_jkt = dpop_signer.as_ref().map(|signer| signer.thumbprint());
        let dpop_ctx = dpop_signer.as_deref().map(|signer| DpopRequestContext {
            signer,
            nonces: self.dpop.nonces(),
        });
        let scope = scopes.join(" ");
        let mut form = vec![
            ("grant_type", TOKEN_EXCHANGE_GRANT),
            ("resource", discovered.resource.resource.as_str()),
            ("requested_token_type", ACCESS_TOKEN_TYPE),
            ("subject_token", subject_token.as_str()),
            ("subject_token_type", ACCESS_TOKEN_TYPE),
        ];
        if !scope.is_empty() {
            form.push(("scope", &scope));
        }
        let response: TokenResponse = self.post_form(discovered, form, dpop_ctx).await?;
        // RFC 8693 §2.2.1: `issued_token_type` is REQUIRED. A token of
        // another type isn't one to present as a bearer.
        if response.issued_token_type.as_deref() != Some(ACCESS_TOKEN_TYPE) {
            return Err(OAuthClientError::TokenExchange(format!(
                "the token endpoint issued `{}`, not an access token",
                response
                    .issued_token_type
                    .as_deref()
                    .unwrap_or("an untyped token")
            )));
        }
        response.into_token_set_for_dpop(
            scopes,
            dpop_jkt.as_deref(),
            self.dpop.is_required(discovered),
        )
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

    fn require_client_authentication(
        &self,
        discovered: &Discovered,
        grant: &str,
    ) -> Result<(), OAuthClientError> {
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_server(&discovered.server, &self.credentials));
        if method == ClientAuthMethod::None {
            return Err(OAuthClientError::Discovery(format!(
                "the `{grant}` grant authenticates the client, and client `{}` has no secret or client assertion",
                self.credentials.client_id
            )));
        }
        Ok(())
    }

    async fn post_form<T: serde::de::DeserializeOwned>(
        &self,
        discovered: &Discovered,
        form: Vec<(&str, &str)>,
        dpop: Option<DpopRequestContext<'_>>,
    ) -> Result<T, OAuthClientError> {
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_server(&discovered.server, &self.credentials));
        let assertion = self
            .assertion_signer
            .as_deref()
            .map(|signer| (signer, discovered.server.issuer.as_str()));
        let auth = TokenEndpointAuth::resolve(method, &self.credentials, assertion)?;
        post_form_with_dpop(
            &self.http,
            &self.network,
            &discovered.server.token_endpoint,
            "the token endpoint",
            &self.credentials,
            auth,
            form,
            dpop,
        )
        .await
    }
}
