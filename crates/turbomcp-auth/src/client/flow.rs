//! The OAuth 2.1 authorization-code + PKCE flow, MCP-shaped.
//!
//! [`OAuthClient`] drives everything after the interactive step: discovery
//! ([RFC 9728]/[RFC 8414]), registration, PKCE ([RFC 7636] `S256`), the
//! RFC 8707 `resource` parameter on both the authorization and token requests,
//! RFC 9207 `iss` validation of the authorization response, token exchange, and
//! refresh. The one thing it cannot do is open a browser:
//! [`begin`](OAuthClient::begin) hands back the authorization URL, the
//! embedding application delivers the user to it and returns the redirect
//! callback to [`complete`](OAuthClient::complete).
//!
//! [RFC 7636]: https://datatracker.ietf.org/doc/html/rfc7636
//! [RFC 9728]: https://datatracker.ietf.org/doc/html/rfc9728
//! [RFC 8414]: https://datatracker.ietf.org/doc/html/rfc8414

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use zeroize::Zeroizing;

use super::challenge::BearerChallenge;
use super::discovery::{
    AuthorizationServerMetadata, ProtectedResourceMetadata,
    discover_authorization_server_with_policy, discover_protected_resource_with_options,
    require_secure_url, same_issuer, same_origin,
};
use super::dpop::{DpopClientState, DpopMode, DpopSigner};
use super::registration::{ClientCredentials, RegistrationStrategy};
use super::store::{CredentialStore, MemoryCredentialStore};
use super::token_endpoint::{
    ClientAssertionSigner, ClientAuthMethod, DpopRequestContext, TokenEndpointAuth, TokenResponse,
    post_form_with_dpop, random_urlsafe,
};
use super::{OAuthClientError, TokenSet};

/// The most authorization servers discovery tries from one resource's
/// metadata, preferred ones first.
const MAX_AUTHORIZATION_SERVERS_TRIED: usize = 8;

/// Everything discovery produced for one MCP server: its protected-resource
/// metadata and the selected authorization server's validated metadata.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Discovered {
    /// The MCP server's RFC 9728 document.
    pub resource: ProtectedResourceMetadata,
    /// The selected authorization server's validated metadata.
    pub server: AuthorizationServerMetadata,
}

/// The per-authorization record the client MUST keep between opening the
/// browser and receiving the callback: PKCE verifier, `state`, and the
/// recorded expected issuer (RFC 9207 depends on this being authentic).
///
/// `Debug` is redacted: the PKCE verifier is a secret (a leaked verifier lets
/// an attacker who also has the code complete the exchange), so it never
/// renders.
///
/// Serializable so a native app can persist it across a process restart
/// between opening the browser and receiving the callback. The PKCE verifier
/// and `state` are credentials: store them with the same protection as
/// tokens, and validate the callback with
/// [`complete`](OAuthClient::complete) after deserializing.
#[derive(Serialize, Deserialize)]
#[non_exhaustive]
pub struct PendingAuthorization {
    /// Where to send the user's browser.
    pub authorize_url: String,
    /// The `state` value bound to this authorization.
    pub state: String,
    pkce_verifier: Zeroizing<String>,
    expected_issuer: String,
    expected_resource: String,
    iss_advertised: bool,
    /// Whether `authorization_endpoint` was on a different origin from
    /// `expected_issuer` when this authorization began (RFC 9207 cross-origin
    /// mix-up protection).
    #[serde(default)]
    authorization_on_other_origin: bool,
    /// The `token_endpoint` recorded when this authorization began; bound at
    /// [`OAuthClient::complete`] when non-empty.
    #[serde(default)]
    expected_token_endpoint: String,
    /// The `client_id` recorded when this authorization began; bound at
    /// [`OAuthClient::complete`] when non-empty.
    #[serde(default)]
    expected_client_id: String,
    /// The exact `redirect_uri` sent to the authorization endpoint for this
    /// round; echoed verbatim at [`OAuthClient::complete`] (RFC 6749 §4.1.3).
    #[serde(default)]
    redirect_uri: String,
    scopes: Vec<String>,
    /// When `begin` made it, as Unix epoch seconds; a callback past
    /// [`PENDING_TTL`] is refused. Wall-clock time is used instead of
    /// `Instant` so the value survives serialization.
    created_at_epoch_secs: u64,
}

impl PendingAuthorization {
    /// Whether this authorization has waited longer than [`PENDING_TTL`].
    #[must_use]
    pub fn is_expired(&self) -> bool {
        epoch_secs().saturating_sub(self.created_at_epoch_secs) > PENDING_TTL.as_secs()
    }

    /// The `redirect_uri` bound to this authorization round (empty only for
    /// legacy serialized records created before per-round binding).
    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// How long an authorization may wait for its callback. A user finishes in
/// minutes; a callback days later is replayed or stale, and its code (if it
/// still worked) would bind tokens to an authorization nobody is driving.
pub const PENDING_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

impl std::fmt::Debug for PendingAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAuthorization")
            .field("authorize_url", &"<redacted>")
            .field("state", &"<redacted>")
            .field("pkce_verifier", &"<redacted>")
            .field(
                "expected_issuer",
                &crate::network::sanitize_url_for_debug(&self.expected_issuer),
            )
            .field(
                "expected_resource",
                &crate::network::sanitize_url_for_debug(&self.expected_resource),
            )
            .field(
                "expected_token_endpoint",
                &(!self.expected_token_endpoint.is_empty())
                    .then(|| crate::network::sanitize_url_for_debug(&self.expected_token_endpoint)),
            )
            .field("expected_client_id", &self.expected_client_id)
            .field(
                "redirect_uri",
                &(!self.redirect_uri.is_empty())
                    .then(|| crate::network::sanitize_url_for_debug(&self.redirect_uri)),
            )
            .field("iss_advertised", &self.iss_advertised)
            .field(
                "authorization_on_other_origin",
                &self.authorization_on_other_origin,
            )
            .field("scopes", &self.scopes)
            .field("created_at_epoch_secs", &self.created_at_epoch_secs)
            .finish()
    }
}

/// The parameters of the authorization-response redirect, parsed from its
/// query string.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct CallbackParams {
    /// `code` — the authorization code.
    pub code: Option<String>,
    /// `state` — must match [`PendingAuthorization::state`].
    pub state: Option<String>,
    /// `iss` — RFC 9207 issuer identification.
    pub iss: Option<String>,
    /// `error` / `error_description` — an error response.
    pub error: Option<String>,
    /// Human-readable error detail.
    pub error_description: Option<String>,
}

impl std::fmt::Debug for CallbackParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackParams")
            .field("code", &self.code.as_ref().map(|_| "<redacted>"))
            .field("state", &self.state.as_ref().map(|_| "<redacted>"))
            .field("iss", &self.iss)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl CallbackParams {
    /// Parse from a query string (with or without the leading `?`) or a full
    /// redirect URL.
    #[must_use]
    pub fn from_query(query_or_url: &str) -> Self {
        let without_fragment = query_or_url
            .split_once('#')
            .map_or(query_or_url, |(before, _)| before);
        let query = without_fragment
            .split_once('?')
            .map_or(without_fragment, |(_, q)| q);
        let mut out = Self::default();
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "code" => out.code = Some(v.into_owned()),
                "state" => out.state = Some(v.into_owned()),
                "iss" => out.iss = Some(v.into_owned()),
                "error" => out.error = Some(v.into_owned()),
                "error_description" => out.error_description = Some(v.into_owned()),
                _ => {}
            }
        }
        out
    }
}

/// The MCP OAuth 2.1 client engine. See the [module docs](self).
pub struct OAuthClient {
    http: reqwest::Client,
    network: crate::NetworkPolicy,
    resource: String,
    redirect_uri: String,
    strategy: RegistrationStrategy,
    store: Arc<dyn CredentialStore>,
    /// Optional caller-pinned authorization server issuer.
    expected_issuer: Option<String>,
    /// Allow callbacks without RFC 9207 `iss` when `authorization_endpoint` is
    /// on a different origin from `issuer` (default `false`). Never relaxes an
    /// advertised `authorization_response_iss_parameter_supported` or a
    /// mismatched `iss`.
    allow_missing_response_issuer: bool,
    /// Fall back to RFC 9728 well-known URLs when a challenge's advertised
    /// `resource_metadata` URL answers HTTP 404 (default `false`).
    metadata_404_fallback: bool,
    /// An explicit token-endpoint method, instead of the one registration
    /// and authorization-server metadata imply.
    auth_method: Option<ClientAuthMethod>,
    /// The signer `private_key_jwt` produces client assertions with.
    assertion_signer: Option<Arc<dyn ClientAssertionSigner>>,
    /// DPoP mode, optional caller-supplied signer, per-issuer ephemeral keys,
    /// and origin-keyed AS nonce cache (RFC 9449).
    dpop: DpopClientState,
    /// Whether `begin` appends RFC 9449 §10 `dpop_jkt` to the authorization
    /// request URL when DPoP is active.
    dpop_code_binding: bool,
    /// In-process per-issuer refresh serialization so concurrent tasks sharing
    /// an `OAuthClient` never redeem a rotating refresh token twice, even when
    /// using a custom `CredentialStore` whose `refresh_guard` is the no-op default.
    refresh_locks: parking_lot::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClient")
            .field(
                "resource",
                &crate::network::sanitize_url_for_debug(&self.resource),
            )
            .field(
                "redirect_uri",
                &crate::network::sanitize_url_for_debug(&self.redirect_uri),
            )
            .field(
                "expected_issuer",
                &self
                    .expected_issuer
                    .as_deref()
                    .map(crate::network::sanitize_url_for_debug),
            )
            .finish_non_exhaustive()
    }
}

impl OAuthClient {
    /// An engine for the MCP server at `resource` (its canonical RFC 8707
    /// URI — e.g. `https://mcp.example.com/mcp`), redirecting the browser
    /// back to `redirect_uri`, registering via `strategy`. Credentials and
    /// tokens persist in a process-lifetime [`MemoryCredentialStore`] until
    /// [`with_store`](Self::with_store) supplies something durable.
    ///
    /// Outbound traffic follows [`NetworkPolicy::public_only`](crate::NetworkPolicy::public_only):
    /// HTTPS to public addresses only. Discovery follows URLs the MCP server
    /// chooses (its metadata names the authorization server, which names the
    /// token and registration endpoints), so a hostile or compromised server
    /// could otherwise aim this client at the internal network it runs on.
    /// For a trusted internal or local server, opt out with
    /// [`with_network_policy`](Self::with_network_policy), e.g.
    /// `NetworkPolicy::default()` or `public_only().with_allowed_ranges(…)`.
    ///
    /// # Panics
    /// If the TLS backend can't initialize, which the HTTP client needs; or
    /// if `strategy` registers dynamically with `redirect_uris` that don't
    /// include `redirect_uri`, which the authorization server would refuse
    /// at every authorization ("the redirect URI MUST match one registered").
    #[must_use]
    pub fn new(
        resource: impl Into<String>,
        redirect_uri: impl Into<String>,
        strategy: RegistrationStrategy,
    ) -> Self {
        let redirect_uri = redirect_uri.into();
        if let Some(registered) = strategy.dynamic_redirect_uris() {
            assert!(
                registered.contains(&redirect_uri),
                "OAuthClient: redirect_uri `{redirect_uri}` is not among the redirect_uris \
                 dynamic registration asks for ({})",
                registered.join(", ")
            );
        }
        Self::try_new(resource, redirect_uri, strategy).expect("HTTP client initialization")
    }

    /// Fallible counterpart to [`new`](Self::new).
    ///
    /// # Errors
    /// [`OAuthClientError::Registration`] if `strategy` dynamically registers
    /// `redirect_uris` that do not contain `redirect_uri`, or
    /// [`OAuthClientError::Discovery`] if HTTP client initialization fails.
    pub fn try_new(
        resource: impl Into<String>,
        redirect_uri: impl Into<String>,
        strategy: RegistrationStrategy,
    ) -> Result<Self, OAuthClientError> {
        let redirect_uri = redirect_uri.into();
        if let Some(registered) = strategy.dynamic_redirect_uris()
            && !registered.contains(&redirect_uri)
        {
            return Err(OAuthClientError::Registration(format!(
                "OAuthClient: redirect_uri `{redirect_uri}` is not among the redirect_uris \
                 dynamic registration asks for ({})",
                registered.join(", ")
            )));
        }
        let network = crate::NetworkPolicy::public_only();
        let http = network
            .http_client()
            .map_err(|e| OAuthClientError::Discovery(e.to_string()))?;
        Ok(Self {
            http,
            network,
            resource: resource.into(),
            redirect_uri,
            strategy,
            store: Arc::new(MemoryCredentialStore::default()),
            expected_issuer: None,
            allow_missing_response_issuer: false,
            metadata_404_fallback: false,
            auth_method: None,
            assertion_signer: None,
            dpop: DpopClientState::default(),
            dpop_code_binding: false,
            refresh_locks: parking_lot::Mutex::new(BTreeMap::new()),
        })
    }

    /// Configure outbound address policy and rebuild the redirect-disabled client.
    ///
    /// Builds a fresh HTTP client, so set the policy first: a client set
    /// earlier (`with_customized_http_client`) is replaced.
    ///
    /// # Errors
    /// Returns an error if HTTP client initialization fails.
    pub fn with_network_policy(
        mut self,
        policy: crate::NetworkPolicy,
    ) -> Result<Self, OAuthClientError> {
        self.http = policy
            .http_client()
            .map_err(|e| OAuthClientError::Discovery(e.to_string()))?;
        self.network = policy;
        Ok(self)
    }

    /// Customize the HTTP client (TLS roots, client certs, headers) while
    /// preserving the active [`NetworkPolicy`](crate::NetworkPolicy)'s
    /// redirect, proxy, and DNS defenses.
    ///
    /// # Errors
    /// Returns an error if HTTP client initialization fails.
    pub fn with_customized_http_client(
        mut self,
        customize: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Self, OAuthClientError> {
        self.http = self
            .network
            .build_http_client(customize)
            .map_err(|e| OAuthClientError::Discovery(e.to_string()))?;
        Ok(self)
    }

    /// Persist credentials/tokens in `store` (issuer-keyed; see
    /// [`CredentialStore`]).
    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn CredentialStore>) -> Self {
        self.store = store;
        self
    }

    /// Pin the expected authorization server issuer.
    ///
    /// When set, [`discover`](Self::discover) filters the resource's
    /// `authorization_servers` strictly to entries matching `issuer` before
    /// fetching any authorization-server metadata, returning
    /// [`OAuthClientError::IssuerChanged`] if absent. Every subsequent flow
    /// method ([`credentials`](Self::credentials), [`begin`](Self::begin),
    /// [`begin_with_redirect_uri`](Self::begin_with_redirect_uri),
    /// [`complete`](Self::complete), [`refresh`](Self::refresh), and
    /// [`stored_tokens`](Self::stored_tokens)) also verifies that
    /// `discovered.server.issuer` matches `issuer`.
    #[must_use]
    pub fn with_expected_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.expected_issuer = Some(issuer.into());
        self
    }

    /// Whether to allow authorization callbacks that omit the RFC 9207 `iss`
    /// parameter when the authorization endpoint is on a different origin from
    /// the issuer (default `false`).
    ///
    /// Requiring `iss` on cross-origin authorization endpoints defends against
    /// mix-up attacks even when the server omits
    /// `authorization_response_iss_parameter_supported`. Opting in only relaxes
    /// that cross-origin check for legacy servers; it never relaxes an
    /// advertised `authorization_response_iss_parameter_supported` or permits a
    /// mismatched `iss`.
    #[must_use]
    pub fn with_allow_missing_response_issuer(mut self, allow: bool) -> Self {
        self.allow_missing_response_issuer = allow;
        self
    }

    /// Fall back to RFC 9728 well-known protected-resource metadata URLs when
    /// a `WWW-Authenticate` challenge's advertised `resource_metadata` URL
    /// answers HTTP 404 (default `false`). A document that is fetched and
    /// names a different `resource` is still hard-rejected.
    #[must_use]
    pub fn with_metadata_404_fallback(mut self, fallback: bool) -> Self {
        self.metadata_404_fallback = fallback;
        self
    }

    /// Use `method` at the token endpoint instead of the one registration
    /// and authorization-server metadata imply. `private_key_jwt` also needs
    /// [`with_private_key_jwt`](Self::with_private_key_jwt) or
    /// [`with_client_assertion_signer`](Self::with_client_assertion_signer).
    #[must_use]
    pub fn with_client_auth_method(mut self, method: ClientAuthMethod) -> Self {
        self.auth_method = Some(method);
        self
    }

    /// Authenticate at the token endpoint with a `private_key_jwt` assertion
    /// signed by `assertion` (RFC 7523): no client secret is sent.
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

    /// Authenticate at the token endpoint with `private_key_jwt` assertions
    /// produced asynchronously by an external [`ClientAssertionSigner`] (for
    /// example, AWS/GCP/Azure KMS, Vault Transit, or a PKCS#11 HSM).
    #[must_use]
    pub fn with_client_assertion_signer(mut self, signer: Arc<dyn ClientAssertionSigner>) -> Self {
        self.assertion_signer = Some(signer);
        self.auth_method = Some(ClientAuthMethod::PrivateKeyJwt);
        self
    }

    /// Control when this client enables DPoP sender-constraining (default:
    /// [`DpopMode::Auto`]).
    #[must_use]
    pub fn with_dpop_mode(mut self, mode: DpopMode) -> Self {
        self.dpop = self.dpop.with_mode(mode);
        self
    }

    /// Supply a persistent or externally backed [`DpopSigner`] (for example, a
    /// reloaded [`DpopKey`](super::DpopKey) or a KMS/HSM signer) instead of an
    /// ephemeral in-memory key pair.
    #[must_use]
    pub fn with_dpop_signer(mut self, signer: Arc<dyn DpopSigner>) -> Self {
        self.dpop = self.dpop.with_signer(signer);
        self
    }

    /// Include RFC 9449 §10 `dpop_jkt` on authorization requests when DPoP is
    /// active for the discovered server (default: `false`).
    #[must_use]
    pub fn with_dpop_code_binding(mut self, bind: bool) -> Self {
        self.dpop_code_binding = bind;
        self
    }

    /// Resolve the active [`DpopSigner`] for `discovered`, if DPoP applies
    /// under this client's configured [`DpopMode`] and server metadata.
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

    fn check_expected_issuer(&self, discovered_issuer: &str) -> Result<(), OAuthClientError> {
        if let Some(expected) = &self.expected_issuer
            && !same_issuer(expected, discovered_issuer)
        {
            return Err(OAuthClientError::IssuerChanged {
                expected: expected.clone(),
                discovered: discovered_issuer.to_owned(),
            });
        }
        Ok(())
    }

    /// Resolve the configured/derived token-endpoint authentication.
    fn token_auth<'a>(
        &'a self,
        server: &'a AuthorizationServerMetadata,
        credentials: &ClientCredentials,
    ) -> Result<TokenEndpointAuth<'a>, OAuthClientError> {
        let method = self
            .auth_method
            .unwrap_or_else(|| ClientAuthMethod::for_server(server, credentials));
        let assertion = self
            .assertion_signer
            .as_deref()
            .map(|signer| (signer, server.issuer.as_str()));
        TokenEndpointAuth::resolve(method, credentials, assertion)
    }

    /// The MCP server URL this engine authorizes for. The `resource`
    /// parameter it sends is what that server's protected resource metadata
    /// publishes, verbatim (which may be an ancestor of this URL): "the
    /// resource identifier exactly as published", so the token's audience is
    /// the one the server validates.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }

    /// Run discovery: Protected Resource Metadata (from the 401 challenge's
    /// `resource_metadata` URL when given, else the well-known fallbacks),
    /// then the first advertised authorization server's metadata (validated;
    /// PKCE support required).
    ///
    /// # Errors
    /// Discovery/validation failures; [`OAuthClientError::PkceUnsupported`]
    /// when the AS does not advertise PKCE.
    pub async fn discover(
        &self,
        challenge: Option<&BearerChallenge>,
    ) -> Result<Discovered, OAuthClientError> {
        let resource_meta = discover_protected_resource_with_options(
            &self.http,
            &self.resource,
            challenge.and_then(|c| c.resource_metadata.as_deref()),
            &self.network,
            self.metadata_404_fallback,
        )
        .await?;
        let candidates: Vec<&String> = if let Some(expected) = &self.expected_issuer {
            let matching: Vec<&String> = resource_meta
                .authorization_servers
                .iter()
                .filter(|issuer| same_issuer(expected, issuer))
                .collect();
            if matching.is_empty() {
                return Err(OAuthClientError::IssuerChanged {
                    expected: expected.clone(),
                    discovered: resource_meta.authorization_servers.join(", "),
                });
            }
            matching
        } else {
            // Selection among several advertised servers is the client's call
            // (RFC 9728 §7.6): one this client holds pre-registered credentials
            // for first, then the rest in the order advertised, the first whose
            // metadata validates winning. Taking only the first left a client
            // stranded when that one was down.
            let preferred = self.strategy.preregistered_issuers();
            let mut ordered: Vec<&String> = resource_meta
                .authorization_servers
                .iter()
                .filter(|issuer| preferred.iter().any(|p| same_issuer(p, issuer)))
                .collect();
            ordered.extend(
                resource_meta
                    .authorization_servers
                    .iter()
                    .filter(|issuer| !preferred.iter().any(|p| same_issuer(p, issuer))),
            );
            ordered
        };
        let mut last =
            OAuthClientError::Discovery("the resource names no authorization server".into());
        // Each try is up to three metadata fetches of up to the policy's
        // timeout, at hosts the resource's document chose, so a document
        // naming thousands would stall the flow for days.
        for issuer in candidates.into_iter().take(MAX_AUTHORIZATION_SERVERS_TRIED) {
            match discover_authorization_server_with_policy(&self.http, issuer, &self.network).await
            {
                Ok(server) => {
                    return Ok(Discovered {
                        resource: resource_meta,
                        server,
                    });
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// The credentials to use at the discovered server: previously stored for
    /// this issuer, else obtained via the registration strategy and stored.
    ///
    /// # Errors
    /// Registration failures ([`OAuthClientError::Registration`] /
    /// [`OAuthClientError::IssuerChanged`]);
    /// [`OAuthClientError::Store`] when the store can't be read (nothing is
    /// registered then: a failed read isn't an empty store);
    /// [`OAuthClientError::ClientNotSaved`], carrying the credentials, when
    /// the client registered but the store couldn't save it.
    pub async fn credentials(
        &self,
        discovered: &Discovered,
    ) -> Result<ClientCredentials, OAuthClientError> {
        self.check_expected_issuer(&discovered.server.issuer)?;
        // Configured pre-registered credentials are the authority on who this
        // client is: a client stored earlier for the issuer (a DCR client,
        // say) must not quietly stand in for them.
        let configured = self.strategy.is_preregistered()
            && self
                .strategy
                .preregistered_issuers()
                .iter()
                .any(|issuer| same_issuer(issuer, &discovered.server.issuer));
        // A stored secret past its `client_secret_expires_at` (or with an empty
        // `client_id`) is registered again rather than presented.
        if !configured
            && let Some(mut stored) = self
                .store
                .load_client(&discovered.server.issuer)
                .await
                .map_err(OAuthClientError::Store)?
            && !stored.is_expired()
            && !stored.client_id.trim().is_empty()
        {
            if stored
                .client_secret
                .as_deref()
                .is_some_and(String::is_empty)
            {
                stored.client_secret = None;
            }
            return Ok(stored);
        }
        let credentials = super::registration::obtain_credentials_with_policy(
            &self.http,
            &discovered.server,
            &self.strategy,
            &self.network,
        )
        .await?;
        self.save_client(discovered, &credentials).await?;
        Ok(credentials)
    }

    /// Save `credentials` as this client's at the discovered server, as
    /// [`credentials`](Self::credentials) does after registering: to try
    /// again after [`OAuthClientError::ClientNotSaved`].
    ///
    /// # Errors
    /// [`OAuthClientError::ClientNotSaved`] when the store can't save them.
    pub async fn save_client(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
    ) -> Result<(), OAuthClientError> {
        self.store
            .store_client(&discovered.server.issuer, credentials)
            .await
            .map_err(|error| OAuthClientError::ClientNotSaved {
                credentials: Box::new(credentials.clone()),
                error,
            })
    }

    /// Save `tokens` as this resource's at the discovered server, as
    /// [`complete`](Self::complete) and [`refresh`](Self::refresh) do: to try
    /// again after [`OAuthClientError::TokensNotSaved`].
    ///
    /// # Errors
    /// [`OAuthClientError::TokensNotSaved`] when the store can't save them.
    pub async fn save_tokens(
        &self,
        discovered: &Discovered,
        tokens: &TokenSet,
    ) -> Result<(), OAuthClientError> {
        self.store
            .store_tokens(&discovered.server.issuer, &self.resource, tokens)
            .await
            .map_err(|error| OAuthClientError::TokensNotSaved {
                tokens: Box::new(tokens.clone()),
                error,
            })
    }

    /// Compute the scope set to request, per the spec's selection strategy:
    /// the challenge's `scope` when present, else the resource metadata's
    /// `scopes_supported`, else empty (omit the parameter).
    #[must_use]
    pub fn select_scopes(
        challenge: Option<&BearerChallenge>,
        discovered: &Discovered,
    ) -> Vec<String> {
        if let Some(c) = challenge {
            let scopes = c.scopes();
            if !scopes.is_empty() {
                return scopes;
            }
        }
        discovered
            .resource
            .scopes_supported
            .clone()
            .unwrap_or_default()
    }

    /// `scopes` plus `offline_access` when the authorization server lists it
    /// in `scopes_supported` (2026-07-28: clients "MAY add `offline_access`
    /// ... when the Authorization Server metadata contains it"): an OIDC
    /// authorization server issues a refresh token only for it, and without
    /// one every expiry is a fresh browser flow. For a user's authorization;
    /// a client acting as itself has nothing to refresh.
    #[must_use]
    pub fn with_offline_access(mut scopes: Vec<String>, discovered: &Discovered) -> Vec<String> {
        let offered = discovered
            .server
            .scopes_supported
            .as_ref()
            .is_some_and(|supported| supported.iter().any(|s| s == "offline_access"));
        if offered && !scopes.iter().any(|s| s == "offline_access") {
            scopes.push("offline_access".to_owned());
        }
        scopes
    }

    /// The step-up scope set: the union of previously requested scopes and
    /// the new challenge's scopes (preserving previously granted permissions,
    /// spec §Step-Up Authorization Flow).
    #[must_use]
    pub fn step_up_scopes(previous: &[String], challenged: &[String]) -> Vec<String> {
        let mut seen: BTreeMap<&str, ()> = BTreeMap::new();
        let mut out = Vec::new();
        for scope in previous.iter().chain(challenged) {
            if seen.insert(scope, ()).is_none() {
                out.push(scope.clone());
            }
        }
        out
    }

    /// Build the authorization request: fresh PKCE (`S256`) + `state`, the
    /// RFC 8707 `resource` parameter, and the recorded expected issuer, token
    /// endpoint, client ID, and redirect URI. Send the user's browser to
    /// [`PendingAuthorization::authorize_url`], then feed the redirect to
    /// [`complete`](Self::complete).
    ///
    /// # Errors
    /// Malformed endpoint/redirect URLs from discovery/config, empty
    /// `client_id`, or expected-issuer mismatch.
    pub fn begin(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
        scopes: &[String],
    ) -> Result<PendingAuthorization, OAuthClientError> {
        self.begin_with_redirect_uri(discovered, credentials, scopes, &self.redirect_uri)
    }

    /// Build an authorization request using `redirect_uri` for this round
    /// instead of the client's configured default redirect URI.
    ///
    /// Useful for native/CLI clients that bind a fresh ephemeral
    /// [`LoopbackListener`](super::LoopbackListener) on a runtime scope
    /// step-up round: [`PendingAuthorization`] records `redirect_uri`, and
    /// [`complete`](Self::complete) sends that exact URI in the code exchange
    /// (RFC 6749 §4.1.3).
    ///
    /// # Errors
    /// Malformed endpoint/redirect URLs from discovery/config, empty
    /// `client_id`, or expected-issuer mismatch.
    pub fn begin_with_redirect_uri(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
        scopes: &[String],
        redirect_uri: &str,
    ) -> Result<PendingAuthorization, OAuthClientError> {
        self.check_expected_issuer(&discovered.server.issuer)?;
        if credentials.client_id.trim().is_empty() {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        for endpoint in [
            &discovered.server.issuer,
            &discovered.server.authorization_endpoint,
            &discovered.server.token_endpoint,
        ] {
            self.network
                .validate_url(endpoint)
                .map_err(OAuthClientError::Discovery)?;
        }
        require_secure_url(redirect_uri, "the redirect URI")?;
        require_secure_url(
            &discovered.server.authorization_endpoint,
            "authorization_endpoint",
        )?;
        require_secure_url(&discovered.server.token_endpoint, "token_endpoint")?;
        // RFC 7636 §4.1: 32 random bytes -> 43-char base64url verifier, S256 challenge.
        let pkce_verifier = Zeroizing::new(random_urlsafe(32)?);
        let pkce_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(pkce_verifier.as_bytes()));
        let state = random_urlsafe(24)?;
        let mut authorize_url = url::Url::parse(&discovered.server.authorization_endpoint)
            .map_err(|e| OAuthClientError::Discovery(format!("authorization_endpoint: {e}")))?;
        let dpop_jkt = if self.dpop_code_binding {
            self.dpop
                .resolve_signer(discovered)?
                .map(|signer| signer.thumbprint())
        } else {
            None
        };
        {
            let mut q = authorize_url.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", &credentials.client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("code_challenge", &pkce_challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &state)
                .append_pair("resource", &discovered.resource.resource);
            if let Some(jkt) = &dpop_jkt {
                q.append_pair("dpop_jkt", jkt);
            }
            if !scopes.is_empty() {
                q.append_pair("scope", &scopes.join(" "));
            }
        }
        let authorization_on_other_origin = !same_origin(
            &discovered.server.authorization_endpoint,
            &discovered.server.issuer,
        );
        Ok(PendingAuthorization {
            authorize_url: authorize_url.to_string(),
            state,
            pkce_verifier,
            expected_issuer: discovered.server.issuer.clone(),
            expected_resource: discovered.resource.resource.clone(),
            iss_advertised: discovered
                .server
                .authorization_response_iss_parameter_supported
                == Some(true),
            authorization_on_other_origin,
            expected_token_endpoint: discovered.server.token_endpoint.clone(),
            expected_client_id: credentials.client_id.clone(),
            redirect_uri: redirect_uri.to_owned(),
            scopes: scopes.to_vec(),
            created_at_epoch_secs: epoch_secs(),
        })
    }

    /// Validate the authorization response and exchange the code for tokens.
    ///
    /// Validation order (each a MUST): expected-issuer, server/client binding,
    /// `state` binding, and the RFC 9207 `iss` table (including cross-origin
    /// `authorization_endpoint` enforcement) run **before** the code touches
    /// any token endpoint (and before error params are trusted — a mismatched
    /// response's `error` is never surfaced); then an error response is
    /// reported; then the code is exchanged with the PKCE verifier, the
    /// round's recorded `redirect_uri`, and the `resource` parameter. Tokens
    /// are persisted issuer-keyed.
    ///
    /// # Errors
    /// [`OAuthClientError::Authorization`] on state/iss/binding/error-response
    /// failures; [`OAuthClientError::IssuerChanged`] on expected-issuer
    /// mismatch; [`OAuthClientError::TokenExchange`] when the exchange fails;
    /// [`OAuthClientError::TokensNotSaved`], carrying the tokens, when they
    /// were issued but the store couldn't save them.
    pub async fn complete(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
        pending: PendingAuthorization,
        callback: &CallbackParams,
    ) -> Result<TokenSet, OAuthClientError> {
        self.check_expected_issuer(&discovered.server.issuer)?;
        if credentials.client_id.trim().is_empty() {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        if pending.is_expired() {
            return Err(OAuthClientError::Authorization(format!(
                "the authorization response came after {PENDING_TTL:?}; start again"
            )));
        }
        if discovered.server.issuer != pending.expected_issuer {
            return Err(OAuthClientError::IssuerMismatch {
                expected: pending.expected_issuer,
                got: discovered.server.issuer.clone(),
            });
        }
        if discovered.resource.resource != pending.expected_resource {
            return Err(OAuthClientError::Authorization(format!(
                "resource mismatch: expected `{}`, got `{}`",
                pending.expected_resource, discovered.resource.resource
            )));
        }
        if !pending.expected_token_endpoint.is_empty()
            && discovered.server.token_endpoint != pending.expected_token_endpoint
        {
            return Err(OAuthClientError::Authorization(
                "authorization state belongs to a different token endpoint; \
                 refusing to complete code exchange"
                    .into(),
            ));
        }
        if !pending.expected_client_id.is_empty()
            && credentials.client_id != pending.expected_client_id
        {
            return Err(OAuthClientError::Authorization(
                "authorization state belongs to a different client; \
                 refusing to complete code exchange"
                    .into(),
            ));
        }
        // state: discard mismatches (CSRF / open-redirect protection). The
        // compare is constant-time — the redirect is typically received by a
        // localhost HTTP listener, so a variable-time check would expose a
        // timing oracle on the expected `state` to anything that can hit it.
        let state_ok = callback
            .state
            .as_deref()
            .is_some_and(|s| ct_eq(s.as_bytes(), pending.state.as_bytes()));
        if !state_ok {
            return Err(OAuthClientError::Authorization(
                "authorization response state mismatch; response discarded".into(),
            ));
        }
        // RFC 9207 §2.4 (the MCP table) + cross-origin authorization_endpoint
        // enforcement: simple string comparison with no normalization. Opting
        // into `with_allow_missing_response_issuer(true)` relaxes only the
        // cross-origin requirement when the server did not advertise `iss`,
        // never an advertised `iss` or a mismatched `iss`.
        let cross_origin = pending.authorization_on_other_origin
            || !same_origin(
                &discovered.server.authorization_endpoint,
                &discovered.server.issuer,
            );
        let require_iss =
            pending.iss_advertised || (cross_origin && !self.allow_missing_response_issuer);
        match (&callback.iss, require_iss) {
            (Some(iss), _) => {
                if *iss != pending.expected_issuer {
                    // On mismatch: MUST NOT act on or display error params.
                    return Err(OAuthClientError::IssuerMismatch {
                        expected: pending.expected_issuer.clone(),
                        got: iss.clone(),
                    });
                }
            }
            (None, true) => {
                let message = if pending.iss_advertised {
                    "authorization server advertises iss identification but the response omitted it"
                } else {
                    "authorization endpoint is on a different origin from the issuer and the \
                     response omitted the RFC 9207 iss parameter"
                };
                return Err(OAuthClientError::Authorization(message.into()));
            }
            (None, false) => {}
        }
        if let Some(error) = &callback.error {
            return Err(OAuthClientError::Authorization(format!(
                "authorization failed: {error}{}",
                callback
                    .error_description
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            )));
        }
        let Some(code) = callback.code.as_deref().filter(|c| !c.is_empty()) else {
            return Err(OAuthClientError::Authorization(
                "authorization response carried no code".into(),
            ));
        };

        for endpoint in [
            &discovered.server.issuer,
            &discovered.server.authorization_endpoint,
            &discovered.server.token_endpoint,
        ] {
            self.network
                .validate_url(endpoint)
                .map_err(OAuthClientError::Discovery)?;
        }
        let effective_redirect_uri = if pending.redirect_uri.is_empty() {
            self.redirect_uri.as_str()
        } else {
            pending.redirect_uri.as_str()
        };
        require_secure_url(effective_redirect_uri, "the redirect URI")?;
        let dpop_signer = self.dpop.resolve_signer(discovered)?;
        let dpop_jkt = dpop_signer.as_ref().map(|signer| signer.thumbprint());
        let dpop_ctx = dpop_signer.as_deref().map(|signer| DpopRequestContext {
            signer,
            nonces: self.dpop.nonces(),
        });
        let auth = self.token_auth(&discovered.server, credentials)?;
        let form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", effective_redirect_uri),
            ("code_verifier", pending.pkce_verifier.as_str()),
            ("resource", discovered.resource.resource.as_str()),
        ];
        let token = post_form_with_dpop::<TokenResponse>(
            &self.http,
            &self.network,
            &discovered.server.token_endpoint,
            "authorization_code exchange",
            credentials,
            auth,
            form,
            dpop_ctx,
        )
        .await;
        let token = self
            .unless_client_rejected(token, &discovered.server.issuer)
            .await?;

        let tokens = token.into_token_set_for_dpop(
            &pending.scopes,
            dpop_jkt.as_deref(),
            self.dpop.is_required(discovered),
        )?;
        self.save_tokens(discovered, &tokens).await?;
        Ok(tokens)
    }

    /// `result`, after dropping what is stored for `issuer` when the server
    /// said this client's credentials are no good (`invalid_client`): a DCR
    /// client the server forgot, or whose secret expired, is registered
    /// again next time instead of being presented forever.
    async fn unless_client_rejected<T>(
        &self,
        result: Result<T, OAuthClientError>,
        issuer: &str,
    ) -> Result<T, OAuthClientError> {
        if let Err(e) = &result
            && e.is_invalid_client()
        {
            // The server's answer is the error to report. A store that
            // couldn't forget the client presents it again next time, gets
            // the same answer, and forgets it then.
            let _ = self.store.clear(issuer).await;
        }
        result
    }

    /// Redeem a refresh token (with the `resource` parameter) and persist the
    /// rotated token set.
    ///
    /// # Errors
    /// [`OAuthClientError::TokenExchange`] when the refresh is rejected
    /// (fall back to a fresh interactive authorization);
    /// [`OAuthClientError::Store`] when the store can't be locked or read,
    /// before anything is redeemed; [`OAuthClientError::TokensNotSaved`],
    /// carrying the new tokens, when the store couldn't save them. Keep
    /// using those: the server has retired the refresh token they replace.
    pub async fn refresh(
        &self,
        discovered: &Discovered,
        credentials: &ClientCredentials,
        tokens: &TokenSet,
    ) -> Result<TokenSet, OAuthClientError> {
        self.check_expected_issuer(&discovered.server.issuer)?;
        if credentials.client_id.trim().is_empty() {
            return Err(OAuthClientError::Registration(
                "client_id must not be empty".into(),
            ));
        }
        if tokens.refresh_token.is_none() {
            return Err(OAuthClientError::TokenExchange(
                "no refresh token; re-authorization required".into(),
            ));
        }
        let issuer = &discovered.server.issuer;
        let in_proc_lock = {
            let mut locks = self.refresh_locks.lock();
            if locks.len() >= 256 {
                locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            }
            Arc::clone(
                locks
                    .entry(issuer.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let _in_proc_guard = in_proc_lock.lock().await;
        let _guard = self
            .store
            .refresh_guard(issuer, &self.resource)
            .await
            .map_err(OAuthClientError::Store)?;
        // Another task or process sharing the store may have refreshed this
        // token while we waited for the guard: its set is the live one. Check
        // both `refresh_token` (rotation) and `access_token` (non-rotating AS).
        // A store that can't be read can't say, and redeeming a token it may
        // have rotated could cost the whole token family.
        let newer = self
            .store
            .load_tokens(issuer, &self.resource)
            .await
            .map_err(OAuthClientError::Store)?
            .filter(|stored| {
                stored.refresh_token.as_ref().map(|t| t.as_str())
                    != tokens.refresh_token.as_ref().map(|t| t.as_str())
                    || stored.access_token.as_str() != tokens.access_token.as_str()
            });
        if let Some(stored) = &newer
            && !stored.expires_within(std::time::Duration::from_secs(30))
        {
            return Ok(stored.clone());
        }
        // Redeem the newest refresh token there is: once another refresh has
        // replaced the caller's set, the caller's refresh token is one a
        // rotating server has retired, and it treats a replay as theft (it
        // may revoke the whole token family).
        let tokens = newer
            .as_ref()
            .filter(|stored| stored.refresh_token.is_some())
            .unwrap_or(tokens);
        let Some(refresh_token) = &tokens.refresh_token else {
            return Err(OAuthClientError::TokenExchange(
                "no refresh token; re-authorization required".into(),
            ));
        };
        for endpoint in [
            &discovered.server.issuer,
            &discovered.server.authorization_endpoint,
            &discovered.server.token_endpoint,
        ] {
            self.network
                .validate_url(endpoint)
                .map_err(OAuthClientError::Discovery)?;
        }
        let dpop_signer = self.dpop.resolve_signer(discovered)?;
        let dpop_jkt = dpop_signer.as_ref().map(|signer| signer.thumbprint());
        let dpop_ctx = dpop_signer.as_deref().map(|signer| DpopRequestContext {
            signer,
            nonces: self.dpop.nonces(),
        });
        let auth = self.token_auth(&discovered.server, credentials)?;
        let form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("resource", discovered.resource.resource.as_str()),
        ];
        let token = post_form_with_dpop::<TokenResponse>(
            &self.http,
            &self.network,
            &discovered.server.token_endpoint,
            "refresh_token exchange",
            credentials,
            auth,
            form,
            dpop_ctx,
        )
        .await;
        let token = self
            .unless_client_rejected(token, &discovered.server.issuer)
            .await;
        if let Err(e) = &token
            && e.is_invalid_grant()
        {
            // As for `clear`: the dead token, still stored, gets the same
            // `invalid_grant` next time.
            let _ = self.store.refresh_rejected(issuer, &self.resource).await;
        }
        let token = token?;
        let mut rotated = token.into_token_set_for_dpop(
            &tokens.scopes,
            dpop_jkt.as_deref(),
            self.dpop.is_required(discovered),
        )?;
        // An AS that doesn't rotate the refresh token keeps the old one live.
        if rotated.refresh_token.is_none() {
            rotated.refresh_token = tokens.refresh_token.clone();
        }
        self.save_tokens(discovered, &rotated).await?;
        Ok(rotated)
    }

    /// The stored token set for the discovered issuer + this resource.
    ///
    /// # Errors
    /// [`OAuthClientError::IssuerChanged`] when the discovered issuer does not
    /// match [`with_expected_issuer`](Self::with_expected_issuer);
    /// [`OAuthClientError::Store`] when the store can't be read.
    pub async fn stored_tokens(
        &self,
        discovered: &Discovered,
    ) -> Result<Option<TokenSet>, OAuthClientError> {
        self.check_expected_issuer(&discovered.server.issuer)?;
        self.store
            .load_tokens(&discovered.server.issuer, &self.resource)
            .await
            .map_err(OAuthClientError::Store)
    }
}

/// Constant-time byte-slice equality: no early return on the first differing
/// byte, so comparing a secret-ish token (here the CSRF `state`) leaks no
/// timing signal about how much of it matched. Length still differs fast, but
/// every `state` is 32 characters (24 random bytes, base64url, from
/// [`begin`](OAuthClient::begin)), so that reveals nothing.
pub(super) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_params_parse_from_query_and_url() {
        let p = CallbackParams::from_query(
            "http://127.0.0.1:7777/cb?code=abc&state=xyz&iss=https%3A%2F%2Fas.example",
        );
        assert_eq!(p.code.as_deref(), Some("abc"));
        assert_eq!(p.state.as_deref(), Some("xyz"));
        assert_eq!(p.iss.as_deref(), Some("https://as.example"));

        let p = CallbackParams::from_query("error=access_denied&state=s");
        assert_eq!(p.error.as_deref(), Some("access_denied"));
    }

    #[test]
    fn step_up_unions_scopes_preserving_grants() {
        let previous = vec!["files:read".to_owned(), "profile".to_owned()];
        let challenged = vec!["files:write".to_owned(), "files:read".to_owned()];
        assert_eq!(
            OAuthClient::step_up_scopes(&previous, &challenged),
            vec!["files:read", "profile", "files:write"]
        );
    }

    #[test]
    fn secret_bearing_debug_is_redacted() {
        // A stray `{:?}` on any of these must not spill the secret into logs.
        let tokens = TokenSet {
            access_token: "at-super-secret".to_owned().into(),
            refresh_token: Some("rt-super-secret".to_owned().into()),
            expires_at_epoch_secs: Some(42),
            scopes: vec!["files:read".into()],
            dpop_jkt: None,
        };
        let dbg = format!("{tokens:?}");
        assert!(!dbg.contains("super-secret"), "token leaked: {dbg}");
        assert!(dbg.contains("<redacted>") && dbg.contains("files:read"));

        let creds = ClientCredentials::confidential("public-id", "cs-super-secret");
        let dbg = format!("{creds:?}");
        assert!(!dbg.contains("super-secret"), "client secret leaked: {dbg}");
        assert!(dbg.contains("public-id") && dbg.contains("<redacted>"));

        let pending = PendingAuthorization {
            authorize_url: "https://as.example/authorize?state=s".into(),
            state: "s".into(),
            pkce_verifier: "pv-super-secret".to_owned().into(),
            expected_issuer: "https://as.example".into(),
            expected_resource: "https://mcp.example".into(),
            iss_advertised: true,
            authorization_on_other_origin: false,
            expected_token_endpoint: "https://as.example/token?key=tok-secret".into(),
            expected_client_id: "public-id".into(),
            redirect_uri: "http://127.0.0.1:7777/cb?secret=cb-secret".into(),
            scopes: vec![],
            created_at_epoch_secs: epoch_secs(),
        };
        let dbg = format!("{pending:?}");
        assert!(!dbg.contains("super-secret"), "pkce verifier leaked: {dbg}");
        assert!(
            !dbg.contains("tok-secret"),
            "token endpoint query leaked: {dbg}"
        );
        assert!(
            !dbg.contains("cb-secret"),
            "redirect_uri query leaked: {dbg}"
        );
        assert!(dbg.contains("<redacted>"));

        let client = OAuthClient::new(
            "https://user:pw@mcp.example/mcp?api_key=res-secret#frag",
            "https://cb.example/callback?token=redir-secret#hash",
            RegistrationStrategy::metadata_document("https://client.example/meta.json"),
        )
        .with_expected_issuer("https://as.example?iss_secret=1");
        let client_dbg = format!("{client:?}");
        for leak in [
            "user",
            "pw",
            "res-secret",
            "redir-secret",
            "iss_secret",
            "frag",
            "hash",
        ] {
            assert!(
                !client_dbg.contains(leak),
                "OAuthClient Debug leaked {leak:?}: {client_dbg}"
            );
        }
        assert!(
            client_dbg.contains("https://mcp.example/mcp"),
            "{client_dbg}"
        );
        assert!(
            client_dbg.contains("https://cb.example/callback"),
            "{client_dbg}"
        );

        // A constant-time state compare still accepts the exact match and
        // rejects a differing one.
        assert!(ct_eq(b"abc123", b"abc123"));
        assert!(!ct_eq(b"abc123", b"abc124"));
        assert!(!ct_eq(b"abc", b"abcd"));
    }

    #[test]
    fn pending_authorization_round_trips_and_expires() {
        let pending = PendingAuthorization {
            authorize_url: "https://as.example/authorize?state=state".into(),
            state: "state".into(),
            pkce_verifier: "pkce-verifier".to_owned().into(),
            expected_issuer: "https://as.example".into(),
            expected_resource: "https://mcp.example/mcp".into(),
            iss_advertised: true,
            authorization_on_other_origin: true,
            expected_token_endpoint: "https://as.example/token".into(),
            expected_client_id: "client-1".into(),
            redirect_uri: "http://127.0.0.1:7777/callback".into(),
            scopes: vec!["mcp:tools".into()],
            created_at_epoch_secs: epoch_secs(),
        };
        let encoded = serde_json::to_string(&pending).expect("serialize");
        let decoded: PendingAuthorization = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded.authorize_url, pending.authorize_url);
        assert_eq!(decoded.state, pending.state);
        assert_eq!(decoded.pkce_verifier, pending.pkce_verifier);
        assert_eq!(decoded.expected_issuer, pending.expected_issuer);
        assert_eq!(decoded.expected_resource, pending.expected_resource);
        assert_eq!(decoded.iss_advertised, pending.iss_advertised);
        assert_eq!(
            decoded.authorization_on_other_origin,
            pending.authorization_on_other_origin
        );
        assert_eq!(
            decoded.expected_token_endpoint,
            pending.expected_token_endpoint
        );
        assert_eq!(decoded.expected_client_id, pending.expected_client_id);
        assert_eq!(decoded.redirect_uri(), "http://127.0.0.1:7777/callback");
        assert_eq!(decoded.scopes, pending.scopes);
        assert_eq!(decoded.created_at_epoch_secs, pending.created_at_epoch_secs);
        assert!(!decoded.is_expired());

        // Legacy serialized blobs without the newer binding fields still
        // deserialize cleanly via `#[serde(default)]`.
        let legacy_json = serde_json::json!({
            "authorize_url": "https://as.example/authorize?state=s",
            "state": "s",
            "pkce_verifier": "v",
            "expected_issuer": "https://as.example",
            "expected_resource": "https://mcp.example/mcp",
            "iss_advertised": false,
            "scopes": ["mcp:tools"],
            "created_at_epoch_secs": epoch_secs(),
        });
        let legacy: PendingAuthorization =
            serde_json::from_value(legacy_json).expect("legacy blob deserializes");
        assert!(!legacy.authorization_on_other_origin);
        assert!(legacy.expected_token_endpoint.is_empty());
        assert!(legacy.expected_client_id.is_empty());
        assert!(legacy.redirect_uri().is_empty());

        let stale = PendingAuthorization {
            created_at_epoch_secs: epoch_secs() - PENDING_TTL.as_secs() - 1,
            ..pending
        };
        assert!(stale.is_expired());
    }
}
