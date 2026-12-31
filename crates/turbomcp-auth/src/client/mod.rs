//! The OAuth 2.1 **client** half (feature `oauth-client`): everything an MCP
//! client needs to obtain and maintain tokens for a protected MCP server, per
//! the MCP authorization spec.
//!
//! - [`challenge`] — `WWW-Authenticate` Bearer/DPoP parsing (401/403, step-up, nonces)
//! - [`discovery`] — RFC 9728 Protected Resource Metadata + RFC 8414/OIDC
//!   authorization-server metadata, in the spec's mandatory endpoint order,
//!   with issuer validation and the PKCE MUST-refuse rule
//! - [`dpop`] — RFC 9449 / SEP-1932 DPoP key pairs, signing, thumbprints, and nonce caching
//! - [`registration`] — pre-registered / Client ID Metadata Documents /
//!   RFC 7591 Dynamic Client Registration (with `application_type`)
//! - [`store`] — the issuer-keyed [`CredentialStore`] (spec §Authorization
//!   Server Binding)
//! - [`flow`] — [`OAuthClient`]: PKCE authorization-code flow, RFC 8707
//!   `resource` on every request, RFC 9207 `iss` validation, refresh,
//!   scope step-up
//! - [`machine`] — [`MachineAuthorization`]: client credentials & RFC 8693 token exchange
//! - [`enterprise`] — [`EnterpriseAuthorization`]: SEP-990 ID-JAG enterprise-managed authorization
//! - [`workload`] — [`WorkloadIdentityAuthorization`]: SEP-1933 workload identity federation (`jwt-bearer`)
//!
//! The interactive step is the embedding application's: [`OAuthClient::begin`]
//! returns the URL to open; the redirect callback goes to
//! [`OAuthClient::complete`]. A native or CLI client can receive that
//! redirect with a [`LoopbackListener`] (RFC 8252 §7.3).

pub mod challenge;
pub mod discovery;
pub mod dpop;
pub mod enterprise;
pub mod flow;
pub mod loopback;
pub mod machine;
pub mod registration;
pub mod store;
mod token_endpoint;
pub mod workload;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub use challenge::{
    BearerChallenge, DpopChallenge, parse_bearer_challenge, parse_bearer_challenges,
    parse_dpop_challenge, parse_dpop_challenges,
};
pub use discovery::{AuthorizationServerMetadata, ProtectedResourceMetadata};
pub use dpop::{DpopAlgorithm, DpopKey, DpopMode, DpopNonceStore, DpopSigner};
pub use enterprise::{
    AssertionKind, EnterpriseAuthorization, ID_JAG_PROFILE, IdJag, IdentityAssertion,
    IdentityProvider,
};
pub use flow::{CallbackParams, Discovered, OAuthClient, PendingAuthorization};
pub use loopback::LoopbackListener;
pub use machine::MachineAuthorization;
pub use registration::{
    ApplicationType, ClientCredentials, DynamicRegistration, RegistrationStrategy,
};
pub use store::{CredentialStore, CredentialStoreError, MemoryCredentialStore, StoreResult};
#[cfg(feature = "jwt")]
pub use token_endpoint::ClientAssertion;
pub use token_endpoint::{CLIENT_AUTHENTICATION_JWT_TYP, ClientAssertionSigner, ClientAuthMethod};
pub use workload::{WorkloadAssertionSource, WorkloadIdentityAuthorization};

/// The tokens one authorization produced.
///
/// `Debug` is redacted: the access and refresh tokens are secrets, so they
/// never render (only their presence and the non-secret fields do). Use the
/// public fields directly when you deliberately need the values.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TokenSet {
    /// The bearer access token presented to the MCP server. Wiped from
    /// memory when dropped.
    pub access_token: Zeroizing<String>,
    /// The refresh token, when the AS issued one. Wiped from memory when
    /// dropped.
    pub refresh_token: Option<Zeroizing<String>>,
    /// Access-token expiry as Unix epoch seconds, when known.
    pub expires_at_epoch_secs: Option<u64>,
    /// The scopes this token set was granted (or requested, when the AS
    /// didn't echo a grant).
    pub scopes: Vec<String>,
    /// RFC 7638 JWK thumbprint (`jkt`) when this is a DPoP-bound access token
    /// (`token_type: "DPoP"`, RFC 9449). `None` for bearer tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpop_jkt: Option<String>,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at_epoch_secs", &self.expires_at_epoch_secs)
            .field("scopes", &self.scopes)
            .field("dpop_jkt", &self.dpop_jkt)
            .finish()
    }
}

impl TokenSet {
    /// Whether this access token is sender-constrained with DPoP (RFC 9449).
    #[must_use]
    pub fn is_dpop(&self) -> bool {
        self.dpop_jkt.is_some()
    }

    /// Whether the access token is expired (or expires within `skew`).
    #[must_use]
    pub fn expires_within(&self, skew: std::time::Duration) -> bool {
        let Some(expires_at) = self.expires_at_epoch_secs else {
            return false; // unknown expiry: assume live until the server 401s
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now.saturating_add(skew.as_secs()) >= expires_at
    }
}

/// Failures across the OAuth client flow.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OAuthClientError {
    /// Metadata discovery/validation failed.
    #[error("discovery failed: {0}")]
    Discovery(String),
    /// The authorization server does not advertise PKCE
    /// (`code_challenge_methods_supported`) — MCP clients MUST refuse.
    #[error("authorization server does not advertise PKCE support; refusing to proceed")]
    PkceUnsupported,
    /// A URL the flow would have used is plaintext `http://` to a non-loopback
    /// host (authorization security §Communication Security: authorization
    /// server endpoints MUST be HTTPS, and redirect URIs MUST be `localhost`
    /// or HTTPS).
    #[error("{what} must use https (or a loopback host); refusing plaintext {url}")]
    InsecureUrl {
        /// Which URL this is — the issuer, an endpoint name, the redirect URI.
        what: String,
        /// The offending URL.
        url: String,
    },
    /// Client registration failed or no mechanism applies to this AS.
    #[error("client registration failed: {0}")]
    Registration(String),
    /// Stored/pre-registered credentials belong to a different authorization
    /// server than the one discovery produced (spec §Authorization Server
    /// Binding: never present mismatched credentials).
    #[error(
        "authorization server changed: credentials are for {expected}, discovered {discovered}"
    )]
    IssuerChanged {
        /// The issuer the credentials were registered with.
        expected: String,
        /// The issuer discovery produced.
        discovered: String,
    },
    /// The authorization response failed validation (state mismatch, missing
    /// code, or an AS error response).
    #[error("authorization failed: {0}")]
    Authorization(String),
    /// RFC 9207: the response's `iss` does not identify the recorded
    /// authorization server (possible mix-up attack). The response's error
    /// parameters were not trusted.
    #[error("issuer mismatch in authorization response: expected {expected}, got {got}")]
    IssuerMismatch {
        /// The issuer recorded before redirecting.
        expected: String,
        /// The `iss` the response carried.
        got: String,
    },
    /// The token request failed on the way: the network, the server's own
    /// error (a `5xx`), an answer that didn't parse. Worth retrying.
    #[error("token exchange failed: {0}")]
    TokenExchange(String),
    /// The authorization server answered the token request with an OAuth
    /// error (RFC 6749 §5.2): a definitive answer about this grant or this
    /// client, not a failure to reach it. `invalid_grant` means the code or
    /// refresh token is dead; `invalid_client`, that this client's
    /// credentials are.
    #[error("token request rejected: {error}{}", description.as_deref().map(|d| format!(": {d}")).unwrap_or_default())]
    TokenRejected {
        /// The OAuth `error` code.
        error: String,
        /// The `error_description`, if given.
        description: Option<String>,
    },
    /// The selected token-endpoint authentication method cannot be used
    /// with the material this flow was given (a secret, or a
    /// `private_key_jwt` assertion). Never silently falls back to a
    /// different method the authorization server may not accept.
    #[error("token-endpoint authentication `{method}` requires {requirement}")]
    ClientAuthUnavailable {
        /// The method that could not be used.
        method: ClientAuthMethod,
        /// What the caller must configure.
        requirement: &'static str,
    },
    /// The token endpoint issued an access token of a type this client
    /// can't present (for example, `DPoP` when no DPoP proof was sent,
    /// `Bearer` when DPoP is required, or an unknown scheme).
    #[error("the authorization server issued a `{0}` token; only Bearer tokens are supported")]
    UnsupportedTokenType(String),
    /// The [`CredentialStore`] couldn't read or write, so the flow stopped
    /// rather than guess: a failed read isn't "nothing stored", and acting
    /// as if it were would register a second client or redeem a refresh
    /// token another process may already have rotated.
    #[error("credential store failed: {0}")]
    Store(CredentialStoreError),
    /// The client registered, but the [`CredentialStore`] couldn't save its
    /// credentials. They work: use them, and save them again with
    /// [`OAuthClient::save_client`]. Until they are saved, the next run
    /// registers another client.
    #[error("the registered client's credentials could not be saved: {error}")]
    ClientNotSaved {
        /// The credentials the authorization server issued.
        credentials: Box<ClientCredentials>,
        /// Why the store couldn't save them.
        error: CredentialStoreError,
    },
    /// The authorization server issued new tokens, but the
    /// [`CredentialStore`] couldn't save them. They are good: use them, and
    /// save them again with [`OAuthClient::save_tokens`]. After a refresh a
    /// rotating server has already retired the refresh token these replace,
    /// so a run that loses them has to sign in again.
    #[error("the new tokens could not be saved: {error}")]
    TokensNotSaved {
        /// The tokens the authorization server issued.
        tokens: Box<TokenSet>,
        /// Why the store couldn't save them.
        error: CredentialStoreError,
    },
}

impl OAuthClientError {
    /// Whether the server said the grant (authorization code or refresh
    /// token) is no good: the refresh token should be discarded, not retried.
    #[must_use]
    pub fn is_invalid_grant(&self) -> bool {
        matches!(self, Self::TokenRejected { error, .. } if error == "invalid_grant")
    }

    /// Whether the server said this client's credentials are no good: stored
    /// credentials should be dropped and the client registered again.
    #[must_use]
    pub fn is_invalid_client(&self) -> bool {
        matches!(self, Self::TokenRejected { error, .. } if error == "invalid_client")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The secrets are wiped on drop, and a credential store still persists
    /// them as the same plain JSON.
    #[test]
    fn wiped_secrets_serialize_as_before() {
        let tokens = TokenSet {
            access_token: "at".to_owned().into(),
            refresh_token: Some("rt".to_owned().into()),
            expires_at_epoch_secs: Some(42),
            scopes: vec!["files:read".into()],
            dpop_jkt: None,
        };
        let value = serde_json::to_value(&tokens).unwrap();
        assert_eq!(
            value,
            json!({
                "access_token": "at",
                "refresh_token": "rt",
                "expires_at_epoch_secs": 42,
                "scopes": ["files:read"],
            })
        );
        assert_eq!(serde_json::from_value::<TokenSet>(value).unwrap(), tokens);

        let creds = ClientCredentials::confidential("id", "cs");
        let value = serde_json::to_value(&creds).unwrap();
        assert_eq!(value, json!({ "client_id": "id", "client_secret": "cs" }));
        assert_eq!(
            serde_json::from_value::<ClientCredentials>(value).unwrap(),
            creds
        );
    }
}
