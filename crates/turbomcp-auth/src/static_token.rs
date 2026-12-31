//! Constant-time static bearer token / API-key validation.
//!
//! For single-tenant or internal MCP servers that guard an HTTP/WebSocket
//! endpoint with one or more pre-shared bearer tokens without standing up an
//! OAuth 2.1 authorization server.
//!
//! Every configured token is hashed with SHA-256 and compared against every
//! entry using [`subtle::ConstantTimeEq`] without early return, eliminating
//! both content and length timing side-channels. Raw token strings are held in
//! [`Zeroizing`] storage and wiped on drop; `Debug` never prints tokens or
//! digests.

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use subtle::{Choice, ConditionallySelectable, ConstantTimeEq};
use zeroize::Zeroizing;

use crate::error::AuthError;
use crate::validator::{AuthPrincipal, BearerValidator};

/// Maximum accepted bearer token length (matches `JwtValidator` and
/// `IntrospectionValidator`).
const MAX_TOKEN_BYTES: usize = 64 * 1024;

/// A single static bearer token / API-key entry with its principal `subject`
/// and granted `scopes`.
///
/// The raw secret is stored in [`Zeroizing`] memory and wiped on drop. `Debug`
/// renders only the `subject` and `scopes`.
#[derive(Clone)]
pub struct StaticToken {
    token: Zeroizing<String>,
    subject: String,
    scopes: Vec<String>,
}

impl core::fmt::Debug for StaticToken {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaticToken")
            .field("token", &"<redacted>")
            .field("subject", &self.subject)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl StaticToken {
    /// Define a static token authenticating as `subject` with no scopes.
    #[must_use]
    pub fn new(token: impl Into<String>, subject: impl Into<String>) -> Self {
        Self {
            token: Zeroizing::new(token.into()),
            subject: subject.into(),
            scopes: Vec::new(),
        }
    }

    /// Attach granted scopes to this token (honored by baseline and per-tool
    /// scope enforcement).
    #[must_use]
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// The principal subject this token maps to.
    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// The scopes granted to this token.
    #[must_use]
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }
}

#[derive(Clone)]
struct TokenEntry {
    /// Stored in `Zeroizing<String>` and wiped on drop; never compared
    /// directly on the validation path.
    _token: Zeroizing<String>,
    /// Fixed-length SHA-256 digest of the token, wiped on drop. Comparing
    /// 32-byte digests in constant time eliminates length and content oracles.
    digest: Zeroizing<[u8; 32]>,
    subject: String,
    scopes: Vec<String>,
}

impl TokenEntry {
    fn from_static(entry: StaticToken) -> Result<Self, AuthError> {
        if entry.token.trim().is_empty() {
            return Err(AuthError::InvalidKey(
                "static bearer token must not be empty or whitespace".into(),
            ));
        }
        if entry.token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(AuthError::InvalidKey(
                "static bearer token must not contain whitespace or control characters".into(),
            ));
        }
        if entry.subject.trim().is_empty() {
            return Err(AuthError::InvalidKey(
                "static bearer token subject must not be empty".into(),
            ));
        }
        let digest: [u8; 32] = Sha256::digest(entry.token.as_bytes()).into();
        Ok(Self {
            _token: entry.token,
            digest: Zeroizing::new(digest),
            subject: entry.subject,
            scopes: entry.scopes,
        })
    }
}

/// Constant-time [`BearerValidator`] for static bearer tokens and API keys.
///
/// Every call hashes the presented token with SHA-256 and scans **every**
/// configured entry using [`subtle::ConstantTimeEq`] without early return or
/// secret-dependent branching, eliminating both length and content timing
/// side-channels.
///
/// ```
/// use turbomcp_auth::{BearerValidator, StaticTokenValidator};
///
/// let validator = StaticTokenValidator::new()
///     .with_scoped_token("tok-admin-secret", "admin", ["mcp:read", "mcp:write"])
///     .with_scoped_token("tok-reader-secret", "reader", ["mcp:read"]);
/// ```
#[derive(Clone, Default)]
pub struct StaticTokenValidator {
    entries: Vec<TokenEntry>,
}

impl core::fmt::Debug for StaticTokenValidator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaticTokenValidator")
            .field("keys", &self.entries.len())
            .finish()
    }
}

impl StaticTokenValidator {
    /// An empty validator that rejects every token until entries are added.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Convenience constructor for a single static bearer token.
    ///
    /// Invalid (empty/whitespace/control-character) tokens or empty subjects
    /// are ignored so an unset secret can never authenticate a caller; use
    /// [`try_with_entry`](Self::try_with_entry) to catch misconfiguration at
    /// startup.
    #[must_use]
    pub fn from_token(token: impl Into<String>, subject: impl Into<String>) -> Self {
        Self::new().with_token(token, subject)
    }

    /// Add a static token authenticating as `subject` with no scopes.
    ///
    /// Invalid (empty/whitespace/control-character) tokens or empty subjects
    /// are refused silently (never authenticating any caller). Use
    /// [`try_with_token`](Self::try_with_token) when you want an explicit error.
    #[must_use]
    pub fn with_token(self, token: impl Into<String>, subject: impl Into<String>) -> Self {
        self.with_entry(StaticToken::new(token, subject))
    }

    /// Add a static token authenticating as `subject` with `scopes`.
    ///
    /// Invalid (empty/whitespace/control-character) tokens or empty subjects
    /// are refused silently (never authenticating any caller). Use
    /// [`try_with_scoped_token`](Self::try_with_scoped_token) when you want an
    /// explicit error.
    #[must_use]
    pub fn with_scoped_token(
        self,
        token: impl Into<String>,
        subject: impl Into<String>,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.with_entry(StaticToken::new(token, subject).with_scopes(scopes))
    }

    /// Add a configured [`StaticToken`] entry. Invalid entries (empty token or
    /// subject) are ignored rather than weakening authentication.
    #[must_use]
    pub fn with_entry(mut self, entry: StaticToken) -> Self {
        if let Ok(validated) = TokenEntry::from_static(entry) {
            self.entries.push(validated);
        }
        self
    }

    /// Fallible counterpart to [`with_token`](Self::with_token).
    ///
    /// # Errors
    /// [`AuthError::InvalidKey`] if `token` is empty, contains whitespace or
    /// control characters, or `subject` is empty.
    pub fn try_with_token(
        self,
        token: impl Into<String>,
        subject: impl Into<String>,
    ) -> Result<Self, AuthError> {
        self.try_with_entry(StaticToken::new(token, subject))
    }

    /// Fallible counterpart to [`with_scoped_token`](Self::with_scoped_token).
    ///
    /// # Errors
    /// [`AuthError::InvalidKey`] if `token` is empty, contains whitespace or
    /// control characters, or `subject` is empty.
    pub fn try_with_scoped_token(
        self,
        token: impl Into<String>,
        subject: impl Into<String>,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, AuthError> {
        self.try_with_entry(StaticToken::new(token, subject).with_scopes(scopes))
    }

    /// Fallible counterpart to [`with_entry`](Self::with_entry).
    ///
    /// # Errors
    /// [`AuthError::InvalidKey`] if `entry` has an empty/malformed token or
    /// empty subject.
    pub fn try_with_entry(mut self, entry: StaticToken) -> Result<Self, AuthError> {
        self.entries.push(TokenEntry::from_static(entry)?);
        Ok(self)
    }

    /// Number of active static token entries configured.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no active static tokens are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Validate `token` synchronously in constant time across all configured
    /// entries.
    ///
    /// # Errors
    /// [`AuthError::InvalidToken`] when `token` is empty, oversized, or does
    /// not match any configured key.
    pub fn validate_sync(&self, token: &str) -> Result<AuthPrincipal, AuthError> {
        if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
            return Err(AuthError::InvalidToken("invalid bearer token".into()));
        }
        let presented_digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let mut matched = Choice::from(0u8);
        let mut matched_index: u64 = 0;
        for (idx, entry) in self.entries.iter().enumerate() {
            let eq = presented_digest.ct_eq(&*entry.digest);
            // Check EVERY entry without early return or secret-dependent
            // branching; keep the first match if duplicates were registered.
            let take = eq & !matched;
            matched_index.conditional_assign(&(idx as u64), take);
            matched |= eq;
        }
        if !bool::from(matched) {
            return Err(AuthError::InvalidToken("invalid bearer token".into()));
        }
        let entry = &self.entries[usize::try_from(matched_index).unwrap_or(0)];
        let mut claims = Map::new();
        claims.insert("sub".into(), Value::String(entry.subject.clone()));
        if !entry.scopes.is_empty() {
            claims.insert("scope".into(), Value::String(entry.scopes.join(" ")));
        }
        Ok(AuthPrincipal::new(entry.subject.clone(), claims))
    }
}

impl BearerValidator for StaticTokenValidator {
    fn validate<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<AuthPrincipal, AuthError>> {
        Box::pin(async move { self.validate_sync(token) })
    }
}

/// Constant-time static bearer token / API-key [`turbomcp_service::HttpAuthenticator`] for
/// servers that do not require a full OAuth 2.1 authorization server.
///
/// Wire into `HttpConfig::with_authenticator` directly. Validates
/// `Authorization: Bearer <token>` headers using [`StaticTokenValidator`],
/// answers missing/invalid credentials with RFC 6750 `401` challenges,
/// malformed headers with `400 invalid_request`, and missing scopes with `403
/// insufficient_scope`.
#[cfg(feature = "resource-server")]
#[cfg_attr(docsrs, doc(cfg(feature = "resource-server")))]
pub struct StaticBearerAuthenticator {
    validator: StaticTokenValidator,
    realm: Option<String>,
    required_scopes: Vec<String>,
    scope_rules: Option<turbomcp_core::ScopeRules>,
}

#[cfg(feature = "resource-server")]
impl core::fmt::Debug for StaticBearerAuthenticator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaticBearerAuthenticator")
            .field("keys", &self.validator.len())
            .field("realm", &self.realm)
            .field("required_scopes", &self.required_scopes)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "resource-server")]
impl StaticBearerAuthenticator {
    /// Wrap a [`StaticTokenValidator`] as a [`turbomcp_service::HttpAuthenticator`].
    #[must_use]
    pub fn new(validator: StaticTokenValidator) -> Self {
        Self {
            validator,
            realm: None,
            required_scopes: Vec::new(),
            scope_rules: None,
        }
    }

    /// Convenience constructor for a single static bearer token.
    #[must_use]
    pub fn from_token(token: impl Into<String>, subject: impl Into<String>) -> Self {
        Self::new(StaticTokenValidator::from_token(token, subject))
    }

    /// Set the optional RFC 6750 `realm` parameter included in
    /// `WWW-Authenticate` challenges.
    #[must_use]
    pub fn with_realm(mut self, realm: impl Into<String>) -> Self {
        self.realm = Some(realm.into());
        self
    }

    /// Require every authenticated request to hold these scopes (baseline gate;
    /// answered `403 insufficient_scope` when missing).
    #[must_use]
    pub fn with_required_scopes(
        mut self,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.required_scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// Configure a scope hierarchy honored by both baseline and per-operation
    /// scope checks.
    #[must_use]
    pub fn scope_hierarchy(
        mut self,
        hierarchy: impl turbomcp_core::ScopeHierarchy + 'static,
    ) -> Self {
        self.scope_rules = Some(turbomcp_core::ScopeRules(std::sync::Arc::new(hierarchy)));
        self
    }

    fn unauthorized_challenge(&self, invalid: bool) -> String {
        let scope = (!self.required_scopes.is_empty()).then(|| self.required_scopes.join(" "));
        let mut params = Vec::with_capacity(3);
        if let Some(realm) = self.realm.as_deref() {
            params.push(("realm", realm));
        }
        if invalid {
            params.push(("error", "invalid_token"));
        }
        if let Some(scope) = scope.as_deref() {
            params.push(("scope", scope));
        }
        crate::resource_server::www_authenticate(&params)
    }

    fn insufficient_scope_challenge(&self, scopes: &[String]) -> String {
        let mut scope = String::new();
        for s in scopes.iter().filter(|s| !s.is_empty()) {
            if !scope.is_empty() {
                scope.push(' ');
            }
            scope.push_str(s);
        }
        let mut params = Vec::with_capacity(3);
        if let Some(realm) = self.realm.as_deref() {
            params.push(("realm", realm));
        }
        params.push(("error", "insufficient_scope"));
        if !scope.is_empty() {
            params.push(("scope", scope.as_str()));
        }
        crate::resource_server::www_authenticate(&params)
    }
}

#[cfg(feature = "resource-server")]
impl turbomcp_service::HttpAuthenticator for StaticBearerAuthenticator {
    fn authenticate<'a>(
        &'a self,
        authorization: Option<&'a str>,
    ) -> turbomcp_service::AuthFuture<'a> {
        Box::pin(async move {
            let token = match crate::resource_server::bearer_token(authorization) {
                Ok(token) => token,
                Err(AuthError::MissingToken) => {
                    return turbomcp_service::AuthDecision::challenge(
                        401,
                        self.unauthorized_challenge(false),
                    );
                }
                Err(_) if !authorization.is_some_and(crate::resource_server::names_bearer) => {
                    return turbomcp_service::AuthDecision::challenge(
                        401,
                        self.unauthorized_challenge(false),
                    );
                }
                Err(AuthError::InvalidToken(_)) => {
                    return turbomcp_service::AuthDecision::challenge(
                        401,
                        self.unauthorized_challenge(true),
                    );
                }
                Err(_) => {
                    let mut params = Vec::with_capacity(2);
                    if let Some(realm) = self.realm.as_deref() {
                        params.push(("realm", realm));
                    }
                    params.push(("error", "invalid_request"));
                    return turbomcp_service::AuthDecision::challenge(
                        400,
                        crate::resource_server::www_authenticate(&params),
                    );
                }
            };

            let principal = match self.validator.validate_sync(token) {
                Ok(principal) => principal,
                Err(e) => {
                    tracing::debug!(error = %e, "static bearer token rejected");
                    return turbomcp_service::AuthDecision::challenge(
                        401,
                        self.unauthorized_challenge(true),
                    );
                }
            };

            if !self.required_scopes.is_empty() {
                let required: Vec<&str> = self.required_scopes.iter().map(String::as_str).collect();
                if !turbomcp_core::scopes::satisfies(
                    self.scope_rules.as_ref().map(|rules| rules.0.as_ref()),
                    &principal.scopes,
                    &required,
                ) {
                    return turbomcp_service::AuthDecision::challenge(
                        403,
                        self.insufficient_scope_challenge(&self.required_scopes),
                    );
                }
            }

            turbomcp_service::AuthDecision::Allow(turbomcp_core::Identity::bearer(
                principal.subject,
                principal.claims,
            ))
        })
    }

    fn resource_metadata(&self) -> Value {
        Value::Object(Map::new())
    }

    fn insufficient_scope(&self, scopes: &[String]) -> Option<String> {
        Some(self.insufficient_scope_challenge(scopes))
    }

    fn expired_token(&self) -> Option<String> {
        Some(self.unauthorized_challenge(true))
    }

    fn scope_rules(&self) -> Option<turbomcp_core::ScopeRules> {
        self.scope_rules.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validates_matching_tokens_with_subjects_and_scopes() {
        let validator = StaticTokenValidator::new()
            .with_scoped_token("short", "service-a", ["files:read"])
            .with_scoped_token(
                "much-longer-secret-api-key-value-1234567890",
                "service-b",
                ["files:read", "files:write"],
            )
            .with_token("unscoped-token", "service-c");

        let a = validator.validate("short").await.expect("service-a");
        assert_eq!(a.subject, "service-a");
        assert_eq!(a.scopes, ["files:read"]);

        let b = validator
            .validate("much-longer-secret-api-key-value-1234567890")
            .await
            .expect("service-b");
        assert_eq!(b.subject, "service-b");
        assert_eq!(b.scopes, ["files:read", "files:write"]);

        let c = validator
            .validate("unscoped-token")
            .await
            .expect("service-c");
        assert_eq!(c.subject, "service-c");
        assert!(c.scopes.is_empty());

        for bad in ["", "shor", "short ", " short", "wrong", "SHORT"] {
            assert!(
                matches!(
                    validator.validate(bad).await,
                    Err(AuthError::InvalidToken(_))
                ),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_empty_and_malformed_configured_tokens() {
        for bad in [
            "",
            "   ",
            "has space",
            "has\ttab",
            "has\nnewline",
            "del\x7f",
        ] {
            assert!(
                matches!(
                    StaticTokenValidator::new().try_with_token(bad, "alice"),
                    Err(AuthError::InvalidKey(_))
                ),
                "expected InvalidKey for {bad:?}"
            );
        }
        assert!(matches!(
            StaticTokenValidator::new().try_with_token("valid-key", "   "),
            Err(AuthError::InvalidKey(_))
        ));

        // Infallible builder fails closed on empty tokens rather than allowing empty auth.
        let closed = StaticTokenValidator::from_token("", "admin");
        assert!(closed.is_empty());
        assert!(closed.validate("").await.is_err());
    }

    #[test]
    fn debug_is_redacted() {
        let secret = "super-secret-api-key-do-not-log";
        let entry = StaticToken::new(secret, "alice").with_scopes(["mcp:read"]);
        let entry_dbg = format!("{entry:?}");
        assert!(!entry_dbg.contains(secret), "{entry_dbg}");
        assert!(entry_dbg.contains("<redacted>"));
        assert!(entry_dbg.contains("alice"));

        let validator = StaticTokenValidator::new().with_entry(entry);
        let val_dbg = format!("{validator:?}");
        assert!(!val_dbg.contains(secret), "{val_dbg}");
        assert!(val_dbg.contains("keys: 1"));

        #[cfg(feature = "resource-server")]
        {
            let auth = StaticBearerAuthenticator::new(validator).with_realm("mcp");
            let auth_dbg = format!("{auth:?}");
            assert!(!auth_dbg.contains(secret), "{auth_dbg}");
            assert!(auth_dbg.contains("keys: 1"));
            assert!(auth_dbg.contains("mcp"));
        }
    }

    #[cfg(feature = "resource-server")]
    #[tokio::test]
    async fn static_bearer_authenticator_enforces_http_challenges_and_scopes() {
        use turbomcp_service::{AuthDecision, HttpAuthenticator};

        let validator = StaticTokenValidator::new()
            .with_scoped_token("read-key", "reader", ["files:read"])
            .with_scoped_token("admin-key", "admin", ["files:read", "files:write"]);
        let auth = StaticBearerAuthenticator::new(validator)
            .with_realm("example")
            .with_required_scopes(["files:read"]);

        // Missing header -> 401 without error="invalid_token".
        match auth.authenticate(None).await {
            AuthDecision::Challenge {
                status: 401,
                www_authenticate,
                ..
            } => {
                assert!(
                    www_authenticate.contains("realm=\"example\""),
                    "{www_authenticate}"
                );
                assert!(
                    !www_authenticate.contains("invalid_token"),
                    "{www_authenticate}"
                );
            }
            other => panic!("expected 401 challenge, got {other:?}"),
        }

        // Wrong token -> 401 with error="invalid_token".
        match auth.authenticate(Some("Bearer wrong-key")).await {
            AuthDecision::Challenge {
                status: 401,
                www_authenticate,
                ..
            } => {
                assert!(
                    www_authenticate.contains("error=\"invalid_token\""),
                    "{www_authenticate}"
                );
            }
            other => panic!("expected 401 invalid_token, got {other:?}"),
        }

        // Malformed Bearer -> 400 invalid_request.
        match auth.authenticate(Some("Bearer ")).await {
            AuthDecision::Challenge {
                status: 400,
                www_authenticate,
                ..
            } => {
                assert!(
                    www_authenticate.contains("error=\"invalid_request\""),
                    "{www_authenticate}"
                );
            }
            other => panic!("expected 400 invalid_request, got {other:?}"),
        }

        // Valid token meeting baseline scope -> Allow.
        match auth.authenticate(Some("Bearer read-key")).await {
            AuthDecision::Allow(identity) => {
                assert_eq!(identity.subject(), Some("reader"));
            }
            other => panic!("expected Allow, got {other:?}"),
        }

        // Baseline scope missing -> 403 insufficient_scope.
        let strict = StaticBearerAuthenticator::new(StaticTokenValidator::new().with_scoped_token(
            "read-key",
            "reader",
            ["files:read"],
        ))
        .with_required_scopes(["files:write"]);
        match strict.authenticate(Some("Bearer read-key")).await {
            AuthDecision::Challenge {
                status: 403,
                www_authenticate,
                ..
            } => {
                assert!(
                    www_authenticate.contains("error=\"insufficient_scope\""),
                    "{www_authenticate}"
                );
                assert!(
                    www_authenticate.contains("scope=\"files:write\""),
                    "{www_authenticate}"
                );
            }
            other => panic!("expected 403 insufficient_scope, got {other:?}"),
        }

        // Bare challenge with no realm or scopes renders cleanly as "Bearer".
        let bare = StaticBearerAuthenticator::from_token("k", "u");
        match bare.authenticate(None).await {
            AuthDecision::Challenge {
                status: 401,
                www_authenticate,
                ..
            } => assert_eq!(www_authenticate, "Bearer"),
            other => panic!("expected bare 401, got {other:?}"),
        }
    }
}
