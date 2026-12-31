//! Workload Identity Federation (WIF, SEP-1933 / RFC 7523 §2.1 `jwt-bearer`):
//! non-interactive authentication where a workload presents an externally
//! minted identity JWT assertion (such as a Kubernetes projected
//! ServiceAccount token, SPIFFE JWT-SVID, GitHub Actions OIDC token, or cloud
//! workload identity token) directly to the MCP server's authorization server
//! in exchange for a resource-bound bearer access token.
//!
//! Unlike [`EnterpriseAuthorization`](super::EnterpriseAuthorization) (which
//! exchanges a user SSO assertion at an enterprise IdP for an ID-JAG first),
//! WIF presents the workload's own assertion directly via
//! `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer`.
//!
//! Every discovery and token endpoint obeys [`NetworkPolicy`](crate::NetworkPolicy),
//! issuer pinning (`IssuerChanged` on mismatch), RFC 8707 `resource` binding,
//! and [`Zeroizing`] secret hygiene.

use std::sync::Arc;

use futures::future::BoxFuture;
use zeroize::Zeroizing;

use super::challenge::BearerChallenge;
use super::discovery::{discover_with_policy, same_issuer};
use super::dpop::{DpopClientState, DpopMode, DpopSigner};
use super::flow::Discovered;
use super::registration::ClientCredentials;
use super::token_endpoint::{
    ClientAssertionSigner, ClientAuthMethod, DpopRequestContext, TokenEndpointAuth, TokenResponse,
    post_form_optional_client_with_dpop, require_grant,
};
use super::{OAuthClientError, TokenSet};

/// The RFC 7523 §2.1 JWT bearer authorization grant type.
pub const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// Supplies a fresh external workload identity JWT assertion (for example, a
/// Kubernetes projected ServiceAccount token, SPIFFE JWT-SVID, GitHub Actions
/// OIDC JWT, or cloud workload identity token).
///
/// Called with the target authorization server's `audience` (its issuer
/// identifier) and the MCP server's `resource` identifier so providers that
/// mint audience-scoped tokens on demand can bind `aud` accurately.
pub trait WorkloadAssertionSource: Send + Sync {
    /// Obtain the current workload identity JWT assertion wrapped in
    /// [`Zeroizing`] so it is wiped from memory on drop.
    fn workload_assertion<'a>(
        &'a self,
        audience: &'a str,
        resource: &'a str,
    ) -> BoxFuture<'a, Result<Zeroizing<String>, OAuthClientError>>;
}

/// Workload Identity Federation (`jwt-bearer`, SEP-1933 / RFC 7523 §2.1) for
/// one MCP server. See the [module docs](self).
#[derive(Clone)]
pub struct WorkloadIdentityAuthorization {
    resource: String,
    issuer: String,
    credentials: Option<ClientCredentials>,
    http: reqwest::Client,
    network: crate::NetworkPolicy,
    auth_method: Option<ClientAuthMethod>,
    assertion_signer: Option<Arc<dyn ClientAssertionSigner>>,
    dpop: DpopClientState,
    include_resource: bool,
}

impl std::fmt::Debug for WorkloadIdentityAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadIdentityAuthorization")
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
            .field("include_resource", &self.include_resource)
            .finish_non_exhaustive()
    }
}

impl WorkloadIdentityAuthorization {
    /// Workload identity federation for the MCP server `resource` against the
    /// pinned authorization server `issuer`, authenticating solely via the
    /// workload JWT assertion (RFC 7523 §2.1). Add registered client
    /// credentials with [`with_credentials`](Self::with_credentials) when the
    /// authorization server also requires client authentication.
    ///
    /// Endpoints must be HTTPS on public addresses by default; widen with
    /// [`with_network_policy`](Self::with_network_policy).
    ///
    /// # Panics
    /// If the TLS backend can't initialize, which the HTTP client needs.
    #[must_use]
    pub fn new(resource: impl Into<String>, issuer: impl Into<String>) -> Self {
        Self::try_new(resource, issuer).expect("HTTP client initialization")
    }

    /// Fallible counterpart to [`new`](Self::new).
    ///
    /// # Errors
    /// [`OAuthClientError::Discovery`] if HTTP client initialization fails.
    pub fn try_new(
        resource: impl Into<String>,
        issuer: impl Into<String>,
    ) -> Result<Self, OAuthClientError> {
        let network = crate::NetworkPolicy::public_only();
        let http = network
            .http_client()
            .map_err(|e| OAuthClientError::Discovery(format!("http client: {e}")))?;
        Ok(Self {
            resource: resource.into(),
            issuer: issuer.into(),
            credentials: None,
            http,
            network,
            auth_method: None,
            assertion_signer: None,
            dpop: DpopClientState::default(),
            include_resource: true,
        })
    }

    /// Attach registered OAuth client credentials when the authorization
    /// server requires client authentication alongside the workload assertion.
    #[must_use]
    pub fn with_credentials(mut self, credentials: ClientCredentials) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// Use `method` at the token endpoint when credentials are configured.
    #[must_use]
    pub fn with_client_auth_method(mut self, method: ClientAuthMethod) -> Self {
        self.auth_method = Some(method);
        self
    }

    /// Authenticate as a registered client with `private_key_jwt` alongside
    /// the workload assertion.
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

    /// Authenticate as a registered client with an external async
    /// [`ClientAssertionSigner`] alongside the workload assertion.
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

    /// Whether to include the RFC 8707 `resource` parameter in the token
    /// request (default `true`, per MCP authorization).
    #[must_use]
    pub fn with_include_resource(mut self, include: bool) -> Self {
        self.include_resource = include;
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

    /// The MCP server URL this authorizes for.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// The pinned authorization server issuer.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Discover the MCP server's authorization server (from the 401
    /// challenge's `resource_metadata` when given), pinned to [`Self::issuer`].
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`] or [`OAuthClientError::Discovery`].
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

    /// Exchange a workload identity JWT `assertion` at `discovered`'s token
    /// endpoint for a bearer access token with `scopes` (RFC 7523 §2.1).
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`] when `discovered` belongs to a
    /// different issuer; [`OAuthClientError::Discovery`] when the server
    /// advertises `grant_types_supported` without `jwt-bearer`;
    /// [`OAuthClientError::TokenExchange`] when `assertion` is empty or the
    /// token endpoint rejects the grant.
    pub async fn exchange_assertion(
        &self,
        discovered: &Discovered,
        assertion: &Zeroizing<String>,
        scopes: &[String],
    ) -> Result<TokenSet, OAuthClientError> {
        if !same_issuer(&self.issuer, &discovered.server.issuer) {
            return Err(OAuthClientError::IssuerChanged {
                expected: self.issuer.clone(),
                discovered: discovered.server.issuer.clone(),
            });
        }
        if assertion.trim().is_empty() {
            return Err(OAuthClientError::TokenExchange(
                "workload assertion must not be empty".into(),
            ));
        }
        require_grant(&discovered.server, JWT_BEARER_GRANT)?;

        let scope = scopes.join(" ");
        let mut form = vec![
            ("grant_type", JWT_BEARER_GRANT),
            ("assertion", assertion.as_str()),
        ];
        if self.include_resource {
            form.push(("resource", discovered.resource.resource.as_str()));
        }
        if !scope.is_empty() {
            form.push(("scope", &scope));
        }

        let auth = match &self.credentials {
            Some(credentials) => {
                let method = self.auth_method.unwrap_or_else(|| {
                    ClientAuthMethod::for_server(&discovered.server, credentials)
                });
                let signer = self
                    .assertion_signer
                    .as_deref()
                    .map(|s| (s, discovered.server.issuer.as_str()));
                TokenEndpointAuth::resolve(method, credentials, signer)?
            }
            None => TokenEndpointAuth::None,
        };

        let dpop_signer = self.dpop.resolve_signer(discovered)?;
        let dpop_jkt = dpop_signer.as_ref().map(|signer| signer.thumbprint());
        let dpop_ctx = dpop_signer.as_deref().map(|signer| DpopRequestContext {
            signer,
            nonces: self.dpop.nonces(),
        });
        let response: TokenResponse = post_form_optional_client_with_dpop(
            &self.http,
            &self.network,
            &discovered.server.token_endpoint,
            "the token endpoint",
            self.credentials.as_ref(),
            auth,
            form,
            dpop_ctx,
        )
        .await?;
        response.into_token_set_for_dpop(
            scopes,
            dpop_jkt.as_deref(),
            self.dpop.is_required(discovered),
        )
    }

    /// Run the full flow: discover, request a fresh workload assertion from
    /// `source`, and exchange it for an access token with the challenge's (or
    /// server's advertised) scopes.
    ///
    /// # Errors
    /// As [`discover`](Self::discover), [`WorkloadAssertionSource::workload_assertion`],
    /// and [`exchange_assertion`](Self::exchange_assertion).
    pub async fn authorize(
        &self,
        source: &dyn WorkloadAssertionSource,
        challenge: Option<&BearerChallenge>,
    ) -> Result<TokenSet, OAuthClientError> {
        let discovered = self.discover(challenge).await?;
        let scopes = super::OAuthClient::select_scopes(challenge, &discovered);
        let assertion = source
            .workload_assertion(&discovered.server.issuer, &discovered.resource.resource)
            .await?;
        self.exchange_assertion(&discovered, &assertion, &scopes)
            .await
    }

    /// Run the full flow requesting explicit `scopes` (for example,
    /// [`OAuthClient::step_up_scopes`](super::OAuthClient::step_up_scopes) on
    /// a `403 insufficient_scope` challenge).
    ///
    /// # Errors
    /// As [`discover`](Self::discover), [`WorkloadAssertionSource::workload_assertion`],
    /// and [`exchange_assertion`](Self::exchange_assertion).
    pub async fn authorize_with_scopes(
        &self,
        source: &dyn WorkloadAssertionSource,
        challenge: Option<&BearerChallenge>,
        scopes: &[String],
    ) -> Result<TokenSet, OAuthClientError> {
        let discovered = self.discover(challenge).await?;
        let assertion = source
            .workload_assertion(&discovered.server.issuer, &discovered.resource.resource)
            .await?;
        self.exchange_assertion(&discovered, &assertion, scopes)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_sanitizes_urls() {
        let wif = WorkloadIdentityAuthorization::new(
            "https://user:pw@mcp.example/mcp?tok=secret#frag",
            "https://as.example?iss_tok=secret",
        );
        let dbg = format!("{wif:?}");
        for leak in ["user", "pw", "secret", "frag"] {
            assert!(!dbg.contains(leak), "Debug leaked {leak:?}: {dbg}");
        }
        assert!(dbg.contains("https://mcp.example/mcp"), "{dbg}");
        assert!(dbg.contains("https://as.example/"), "{dbg}");
    }
}
