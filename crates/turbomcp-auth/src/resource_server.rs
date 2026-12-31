//! The OAuth 2.1 **resource server**: the [`HttpAuthenticator`] the HTTP
//! transport wires in.
//!
//! It validates the request's `Authorization: Bearer` token (via a
//! [`BearerValidator`]), enforces a baseline required-scope set, and — on
//! failure — produces the spec's challenges: 401 for a missing/invalid token,
//! 403 for insufficient scope, each carrying `WWW-Authenticate: Bearer …,
//! resource_metadata="…"` so the client can discover how to authenticate
//! (MCP authorization spec §Access).

use serde_json::Value;
use turbomcp_service::{AuthDecision, AuthFuture, HttpAuthenticator};

use crate::error::AuthError;
use crate::metadata::ResourceMetadata;
use crate::validator::BearerValidator;

/// `Retry-After` on a `503` for an unreachable key or introspection backend:
/// long enough not to hammer it, short next to a token's life.
const UNAVAILABLE_RETRY_AFTER_SECS: u64 = 5;

/// An MCP server acting as an OAuth 2.1 resource server.
///
/// Construct one with a [`BearerValidator`] and the resource's
/// [`ResourceMetadata`], then hand it to the HTTP transport
/// (`HttpConfig::with_authenticator`).
#[derive(Debug)]
pub struct ResourceServer<V> {
    validator: V,
    metadata: ResourceMetadata,
    metadata_url: String,
    required_scopes: Vec<String>,
    retain_token: bool,
    scope_rules: Option<turbomcp_core::ScopeRules>,
}

impl<V: BearerValidator> ResourceServer<V> {
    /// A resource server validating tokens with `validator`, advertising
    /// `metadata`, whose metadata document is served at `metadata_url` (the
    /// absolute `…/.well-known/oauth-protected-resource` URL, echoed in the
    /// `WWW-Authenticate` challenge so clients can fetch it).
    ///
    /// # Panics
    /// If the validator names its audiences and the metadata's `resource` is
    /// not one of them. Clients request tokens for exactly that `resource`
    /// (RFC 8707), so such a server would refuse every token issued for it:
    /// an endpoint URL used as one and the origin as the other, say. And if
    /// the metadata names no authorization server, which it "MUST include
    /// ... containing at least one": a client would have nowhere to get a
    /// token.
    #[must_use]
    pub fn new(validator: V, metadata: ResourceMetadata, metadata_url: impl Into<String>) -> Self {
        assert!(
            !metadata.authorization_servers.is_empty(),
            "ResourceServer: the metadata for `{}` names no authorization server; \
             the MCP authorization spec requires at least one, or no client can get a token",
            metadata.resource
        );
        let audiences = validator.audiences();
        assert!(
            audiences.is_empty() || audiences.contains(&metadata.resource),
            "ResourceServer: the metadata's resource `{}` is not an audience the validator \
             accepts ({}); clients request tokens for that resource, so every one would be refused",
            metadata.resource,
            audiences.join(", ")
        );
        Self {
            validator,
            metadata,
            metadata_url: metadata_url.into(),
            required_scopes: Vec::new(),
            retain_token: false,
            scope_rules: None,
        }
    }

    /// What this authorization server's scopes imply: "a broader scope
    /// implies narrower ones" (`files` covering `files:read`, say, with
    /// [`PrefixHierarchy`](turbomcp_core::PrefixHierarchy), or a table with
    /// [`ImpliedScopes`](turbomcp_core::ImpliedScopes)). Applied to the
    /// baseline [`with_required_scopes`](Self::with_required_scopes) here and, through
    /// the transport, to every per-tool and visibility check of the requests
    /// this authorizes. Default: scopes match exactly.
    #[must_use]
    pub fn scope_hierarchy(
        mut self,
        hierarchy: impl turbomcp_core::ScopeHierarchy + 'static,
    ) -> Self {
        self.scope_rules = Some(turbomcp_core::ScopeRules(std::sync::Arc::new(hierarchy)));
        self
    }

    /// Keep each authorized request's bearer token beside it, as a
    /// `SubjectToken`, for a gateway to exchange (RFC 8693) for a token to
    /// an upstream on the caller's behalf (default off). Every handler can
    /// read it then: turn this on only for a server whose handlers are
    /// trusted with its callers' tokens.
    #[must_use]
    pub fn with_token_retention(mut self, retain: bool) -> Self {
        self.retain_token = retain;
        self
    }

    /// Require every request to carry these scopes (a baseline gate). A token
    /// missing any of them is answered 403 `insufficient_scope`. Per-tool
    /// scopes (`#[tool(scopes(…))]`) are checked when the tool is called, and
    /// answered with the same challenge naming the tool's scopes.
    #[must_use]
    pub fn with_required_scopes(
        mut self,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.required_scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// The 401 challenge for a missing or invalid token. `error` distinguishes
    /// "no token at all" (bare challenge) from "token present but bad"
    /// (`error="invalid_token"`, RFC 6750 §3).
    fn unauthorized(&self, invalid: bool) -> AuthDecision {
        AuthDecision::challenge(401, self.unauthorized_challenge(invalid))
    }

    /// The `WWW-Authenticate` value of a `401`: `error="invalid_token"` when
    /// a token was presented and refused, the required scopes, and where the
    /// resource metadata is.
    fn unauthorized_challenge(&self, invalid: bool) -> String {
        let scope = (!self.required_scopes.is_empty()).then(|| self.required_scopes.join(" "));
        let mut params = Vec::with_capacity(3);
        if invalid {
            params.push(("error", "invalid_token"));
        }
        if let Some(scope) = scope.as_deref() {
            params.push(("scope", scope));
        }
        params.push(("resource_metadata", self.metadata_url.as_str()));
        www_authenticate(&params)
    }

    /// The 400 for a malformed Bearer `Authorization` header (RFC 6750 §3.1
    /// `invalid_request`).
    fn bad_request(&self) -> AuthDecision {
        AuthDecision::challenge(
            400,
            www_authenticate(&[
                ("error", "invalid_request"),
                ("resource_metadata", self.metadata_url.as_str()),
            ]),
        )
    }

    /// The 403 challenge for a valid token lacking a required scope
    /// (RFC 6750 §3.1: `error="insufficient_scope"`).
    fn forbidden(&self) -> AuthDecision {
        AuthDecision::challenge(
            403,
            self.insufficient_scope_challenge(&self.required_scopes),
        )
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
        params.push(("error", "insufficient_scope"));
        if !scope.is_empty() {
            params.push(("scope", scope.as_str()));
        }
        params.push(("resource_metadata", self.metadata_url.as_str()));
        www_authenticate(&params)
    }
}

impl<V: BearerValidator> HttpAuthenticator for ResourceServer<V> {
    fn authenticate<'a>(&'a self, authorization: Option<&'a str>) -> AuthFuture<'a> {
        Box::pin(async move {
            let token = match bearer_token(authorization) {
                Ok(token) => token,
                // No credentials, or another scheme's ("attempted using an
                // unsupported authentication method"): the bare challenge,
                // with no error code (RFC 6750 §3.1).
                Err(AuthError::MissingToken) => return self.unauthorized(false),
                Err(_) if !authorization.is_some_and(names_bearer) => {
                    return self.unauthorized(false);
                }
                // A token that can't be one is an invalid token: "Invalid or
                // expired tokens MUST receive a HTTP 401 response", which is
                // what sends a client back for a new one.
                Err(AuthError::InvalidToken(_)) => return self.unauthorized(true),
                // A Bearer header with no token: `400 invalid_request`.
                Err(_) => return self.bad_request(),
            };
            let principal = match self.validator.validate(token).await {
                Ok(principal) => principal,
                Err(AuthError::Unavailable(e)) => {
                    tracing::warn!(error = %e, "bearer token undecided: backend unavailable");
                    return AuthDecision::unavailable(UNAVAILABLE_RETRY_AFTER_SECS);
                }
                Err(e) => {
                    tracing::debug!(error = %e, "bearer token rejected");
                    return self.unauthorized(true);
                }
            };
            if !self.required_scopes.is_empty() {
                let required: Vec<&str> = self.required_scopes.iter().map(String::as_str).collect();
                if !turbomcp_core::scopes::satisfies(
                    self.scope_rules.as_ref().map(|rules| rules.0.as_ref()),
                    &principal.scopes,
                    &required,
                ) {
                    return self.forbidden();
                }
            }
            AuthDecision::Allow(turbomcp_core::Identity::bearer(
                principal.subject,
                principal.claims,
            ))
        })
    }

    fn retains_token(&self) -> bool {
        self.retain_token
    }

    fn expired_token(&self) -> Option<String> {
        Some(self.unauthorized_challenge(true))
    }

    fn scope_rules(&self) -> Option<turbomcp_core::ScopeRules> {
        self.scope_rules.clone()
    }

    fn resource_metadata(&self) -> Value {
        serde_json::to_value(&self.metadata).unwrap_or(Value::Null)
    }

    /// A tool (or any handler) said it needs `scopes`: the same challenge as
    /// the baseline gate's, naming them.
    fn insufficient_scope(&self, scopes: &[String]) -> Option<String> {
        Some(self.insufficient_scope_challenge(scopes))
    }
}

/// Extract the token from an `Authorization: Bearer <token>` header value. The
/// scheme is matched case-insensitively (RFC 7235 / RFC 6750). A header with
/// no token is malformed; a token with whitespace or a control character
/// inside it is an invalid token, refused before it reaches the validator.
pub(crate) fn bearer_token(authorization: Option<&str>) -> Result<&str, AuthError> {
    let header = authorization.ok_or(AuthError::MissingToken)?;
    let (scheme, rest) = header
        .split_once([' ', '\t'])
        .ok_or(AuthError::MalformedHeader)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AuthError::MalformedHeader);
    }
    let token = rest.trim_matches([' ', '\t']);
    if token.is_empty() {
        return Err(AuthError::MalformedHeader);
    }
    if token.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(AuthError::InvalidToken(
            "whitespace or a control character inside the token".into(),
        ));
    }
    Ok(token)
}

/// Build a `Bearer <k>="<v>", …` header value. Values are quoted and stripped
/// of ASCII control characters (including CR/LF) so no value can inject headers
/// or break HTTP serialization.
pub(crate) fn www_authenticate(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return "Bearer".to_owned();
    }
    // Quoted-string escaping (RFC 9110 §5.6.4): a `"` or `\\` in a value
    // would otherwise end it early, and control characters (CR/LF/NUL) would
    // make the header value unserializable or smuggle another header.
    let mut out = String::with_capacity(
        7 + params
            .iter()
            .map(|(k, v)| k.len() + v.len() + 5)
            .sum::<usize>(),
    );
    out.push_str("Bearer ");
    for (idx, (k, v)) in params.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(k);
        out.push_str("=\"");
        for c in v.chars() {
            // HTTP header values (`HeaderValue::from_str`) require visible
            // ASCII; dropping non-ASCII here prevents a bad value from
            // collapsing the whole challenge to bare `Bearer`.
            if !c.is_ascii() || c.is_ascii_control() {
                continue;
            }
            if c == '\\' || c == '"' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
    }
    out
}

/// Whether an `Authorization` value is Bearer's (however malformed).
pub(crate) fn names_bearer(header: &str) -> bool {
    header
        .split_whitespace()
        .next()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bearer_case_insensitively() {
        assert_eq!(bearer_token(Some("Bearer abc")).unwrap(), "abc");
        assert_eq!(bearer_token(Some("bearer abc")).unwrap(), "abc");
        assert!(matches!(bearer_token(None), Err(AuthError::MissingToken)));
        assert!(matches!(
            bearer_token(Some("Basic abc")),
            Err(AuthError::MalformedHeader)
        ));
        assert!(matches!(
            bearer_token(Some("Bearer ")),
            Err(AuthError::MalformedHeader)
        ));
    }

    #[test]
    fn challenge_values_are_escaped() {
        let h = www_authenticate(&[("scope", r#"a"b\c"#)]);
        assert_eq!(h, r#"Bearer scope="a\"b\\c""#);
    }

    #[test]
    fn www_authenticate_shape() {
        let h = www_authenticate(&[
            ("error", "invalid_token"),
            ("resource_metadata", "https://x/.well-known"),
        ]);
        assert_eq!(
            h,
            r#"Bearer error="invalid_token", resource_metadata="https://x/.well-known""#
        );
    }
}
