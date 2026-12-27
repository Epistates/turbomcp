//! [`Identity`] — who made the request.
//!
//! An enum (not an opaque `Box<dyn Any>`) so the common cases are visible to
//! handlers and rate-limit key extractors, with a [`Identity::Custom`] escape
//! hatch for patterns that don't fit (OAuth introspection, etc.).
//!
//! **Redaction:** the [`core::fmt::Debug`] impl never prints
//! claim *values* — only the subject and the set of claim keys — so identities
//! flowing into `tracing` spans don't leak PII (emails, org ids) into telemetry
//! by default.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use serde_json::{Map, Value};

/// A bag of validated identity claims (e.g. decoded JWT/PASETO body),
/// shared rather than copied: a request's context is cloned several times on
/// its way to a handler, and a JWT body runs to kilobytes. Build one from a
/// map with `.into()`.
pub type Claims = Arc<Map<String, Value>>;

/// Escape hatch for identity shapes that don't fit the common variants.
///
/// Implementors are object-safe; the framework holds them behind `Arc`.
pub trait IdentityClaims: fmt::Debug + Send + Sync {
    /// The authenticated subject, if any.
    fn subject(&self) -> Option<&str>;
    /// Look up a claim by key.
    fn claim(&self, key: &str) -> Option<&Value>;
}

/// The identity associated with a request.
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum Identity {
    /// No authentication was declared.
    #[default]
    Anonymous,
    /// Bearer-token identity (PASETO/JWT). Build one with
    /// [`Identity::bearer`]; match it with `Identity::Bearer { sub, .. }`.
    #[non_exhaustive]
    Bearer {
        /// Authenticated subject.
        sub: String,
        /// Decoded claims.
        claims: Claims,
    },
    /// Caller-defined identity.
    Custom(Arc<dyn IdentityClaims>),
}

impl Identity {
    /// A bearer-token identity: the authenticated subject and the token's
    /// validated claims (a map converts with `.into()`, or pass a [`Claims`]).
    #[must_use]
    pub fn bearer(sub: impl Into<String>, claims: impl Into<Claims>) -> Self {
        Self::Bearer {
            sub: sub.into(),
            claims: claims.into(),
        }
    }

    /// Stable issuer-and-subject key for identity-bound sessions, tasks and
    /// quotas. Token rotation and scope changes preserve this key. A
    /// [client acting for itself](Self::is_client) is keyed apart from the
    /// users of the same issuer, so a client whose id reads as a user's
    /// subject never shares that user's key. Anonymous callers have no key;
    /// callers must not log the returned identity data.
    #[must_use]
    pub fn principal_key(&self) -> Option<String> {
        self.subject().map(|subject| {
            let iss = self.claim("iss").and_then(Value::as_str);
            if self.is_client_with_subject(subject) {
                serde_json::to_string(&(iss, subject, "client"))
                    .unwrap_or_else(|_| alloc::format!("{iss:?}:{subject}:client"))
            } else {
                serde_json::to_string(&(iss, subject))
                    .unwrap_or_else(|_| alloc::format!("{iss:?}:{subject}"))
            }
        })
    }

    /// Whether this identity is a client acting for itself rather than for a
    /// user: its subject is its own client id. A client-credentials JWT
    /// names the client as `sub` (RFC 9068 §2.2), and an introspected token
    /// with no `sub` is the client its `client_id` names. The client id is
    /// read from `client_id` (RFC 9068, RFC 7662), `azp` (OpenID Connect's
    /// authorized party, where Keycloak, Auth0 and Entra ID put it) and `cid`
    /// (Okta's). Authorization servers that let clients pick their ids (a
    /// Client ID Metadata Document's URL, say) leave nothing else to tell
    /// such a client from a user with the same subject (RFC 9068 §5); a
    /// user's token names its user as `sub`, so it matches none of the three
    /// but in that very collision.
    #[must_use]
    pub fn is_client(&self) -> bool {
        self.subject()
            .is_some_and(|subject| self.is_client_with_subject(subject))
    }

    fn is_client_with_subject(&self, subject: &str) -> bool {
        ["client_id", "azp", "cid"]
            .into_iter()
            .any(|claim| self.claim(claim).and_then(Value::as_str) == Some(subject))
    }

    /// The authenticated subject, if this identity has one.
    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        match self {
            Self::Anonymous => None,
            Self::Bearer { sub, .. } => Some(sub),
            Self::Custom(c) => c.subject(),
        }
    }

    /// Whether this identity is authenticated (anything other than anonymous).
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        !matches!(self, Self::Anonymous)
    }

    /// The claim *keys* present (never the values) — the redaction-safe view of
    /// the claim set, for logging/telemetry. `Custom` identities expose none
    /// (the trait yields values by key, not an enumerable key set).
    #[must_use]
    pub fn claim_keys(&self) -> Vec<&str> {
        match self {
            Self::Anonymous | Self::Custom(_) => Vec::new(),
            Self::Bearer { claims, .. } => Self::claim_keys_of(claims),
        }
    }

    /// The claim keys of a specific claim set (values intentionally not exposed;
    /// use the typed variant fields for value access).
    fn claim_keys_of(claims: &Claims) -> Vec<&str> {
        claims.keys().map(String::as_str).collect()
    }

    /// Look up a claim *value* by key (for programmatic access such as scope
    /// checks). This does not affect the redaction-safe logging view: `Debug`
    /// and [`claim_keys`](Self::claim_keys) still never print claim values.
    #[must_use]
    pub fn claim(&self, key: &str) -> Option<&Value> {
        match self {
            Self::Anonymous => None,
            Self::Bearer { claims, .. } => claims.get(key),
            Self::Custom(c) => c.claim(key),
        }
    }

    /// The OAuth scopes granted to this identity, read from the standard `scope`
    /// claim and from `scp`, as an array or as a space-delimited string (the
    /// form Microsoft Entra ID issues).
    #[must_use]
    pub fn granted_scopes(&self) -> Vec<String> {
        crate::scopes::granted_by(|claim| self.claim(claim))
    }

    /// Whether this identity holds every scope in `required` exactly (`true`
    /// if the requirement is empty). Anonymous identities hold no scopes.
    ///
    /// No scope hierarchy is consulted here, since none is known to an
    /// identity; a server's checks go through
    /// [`RequestContext::has_scopes`](crate::RequestContext::has_scopes),
    /// which applies the one its authenticator declared.
    #[must_use]
    pub fn has_scopes(&self, required: &[&str]) -> bool {
        crate::scopes::satisfies_claims(None, |claim| self.claim(claim), required)
    }
}

impl fmt::Debug for Identity {
    /// Redaction-aware: prints only subject presence/length and claim *keys*,
    /// never raw subject values (often emails/PII) or claim values.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => f.write_str("Identity::Anonymous"),
            Self::Bearer { sub, claims } => f
                .debug_struct("Identity::Bearer")
                .field("sub_len", &sub.len())
                .field("claim_keys", &Self::claim_keys_of(claims))
                .finish(),
            Self::Custom(c) => f
                .debug_struct("Identity::Custom")
                .field("has_sub", &c.subject().is_some())
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use serde_json::json;

    #[test]
    fn debug_does_not_leak_claim_values() {
        let mut claims = serde_json::Map::new();
        claims.insert("email".into(), json!("secret@example.com"));
        let id = Identity::bearer("alice@example.com", claims);
        let dbg = format!("{id:?}");
        assert!(dbg.contains("sub_len"));
        assert!(!dbg.contains("alice@example.com")); // subject hidden
        assert!(dbg.contains("email")); // key shown
        assert!(!dbg.contains("secret@example.com")); // value hidden
    }

    #[derive(Debug)]
    struct StaticClaims(Value);
    impl IdentityClaims for StaticClaims {
        fn subject(&self) -> Option<&str> {
            Some("custom-sub")
        }
        fn claim(&self, key: &str) -> Option<&Value> {
            (key == "scope").then_some(&self.0)
        }
    }

    #[test]
    fn custom_identity_delegates_and_exposes_no_keys() {
        use alloc::sync::Arc;
        let id = Identity::Custom(Arc::new(StaticClaims(json!("read"))));
        assert_eq!(id.subject(), Some("custom-sub"));
        assert!(id.is_authenticated());
        assert_eq!(id.claim("scope"), Some(&json!("read")));
        assert!(id.claim("other").is_none());
        // The redaction-safe view exposes no keys for Custom (documented).
        assert!(id.claim_keys().is_empty());
        // Scope checks still work through the delegated `scope` claim.
        assert!(id.has_scopes(&["read"]));
        assert!(!id.has_scopes(&["write"]));
        let dbg = format!("{id:?}");
        assert!(dbg.contains("has_sub: true"));
        assert!(!dbg.contains("custom-sub"));
        assert!(!dbg.contains("read")); // Custom Debug never shows values
    }

    /// A token issued to a client acting for itself (client credentials)
    /// carries the client's id as `sub` (RFC 9068 §2.2) or, introspected,
    /// may name only its `client_id`. Either way it is keyed apart from
    /// users: an authorization server that lets clients pick their ids (a
    /// URL client id, say) could otherwise mint a client whose tokens are a
    /// user's principal.
    #[test]
    fn a_client_acting_for_itself_is_keyed_apart_from_users() {
        let claims = |pairs: &[(&str, &str)]| -> serde_json::Map<String, Value> {
            pairs.iter().map(|(k, v)| ((*k).into(), json!(v))).collect()
        };
        let user = Identity::bearer(
            "alice",
            claims(&[
                ("iss", "https://as"),
                ("sub", "alice"),
                ("client_id", "app"),
            ]),
        );
        let as_jwt = Identity::bearer(
            "alice",
            claims(&[
                ("iss", "https://as"),
                ("sub", "alice"),
                ("client_id", "alice"),
            ]),
        );
        let introspected = Identity::bearer(
            "alice",
            claims(&[("iss", "https://as"), ("client_id", "alice")]),
        );
        assert!(!user.is_client());
        assert!(as_jwt.is_client());
        assert!(introspected.is_client());
        assert_ne!(user.principal_key(), as_jwt.principal_key());
        assert_eq!(
            as_jwt.principal_key(),
            introspected.principal_key(),
            "a client is one principal however its token is checked"
        );
        // A user's key is what it was, so what a user owns stays theirs.
        assert_eq!(user.principal_key().unwrap(), r#"["https://as","alice"]"#);
        assert!(!Identity::Anonymous.is_client());
        // Where Keycloak, Auth0 and Entra ID (`azp`) and Okta (`cid`) name the
        // client.
        for claim in ["azp", "cid"] {
            let named = Identity::bearer(
                "alice",
                claims(&[("iss", "https://as"), ("sub", "alice"), (claim, "alice")]),
            );
            assert!(named.is_client(), "{claim}");
            assert_eq!(named.principal_key(), as_jwt.principal_key(), "{claim}");
            let user = Identity::bearer(
                "alice",
                claims(&[("iss", "https://as"), ("sub", "alice"), (claim, "app")]),
            );
            assert!(!user.is_client(), "{claim}");
        }
    }

    #[test]
    fn granted_scopes_reads_scp_array_and_merges_with_scope_string() {
        // `scp` array alone (Azure-style).
        let mut claims = serde_json::Map::new();
        claims.insert("scp".into(), json!(["mcp:use", "admin"]));
        let id = Identity::bearer("u", claims);
        assert!(id.has_scopes(&["mcp:use", "admin"]));
        assert!(!id.has_scopes(&["other"]));

        // Both `scope` (space-delimited) and `scp` (array) contribute.
        let mut claims = serde_json::Map::new();
        claims.insert("scope".into(), json!("read write"));
        claims.insert("scp".into(), json!(["admin"]));
        let id = Identity::bearer("u", claims);
        assert!(id.has_scopes(&["read", "write", "admin"]));
        // Non-string entries in `scp` are skipped, not an error.
        let mut claims = serde_json::Map::new();
        claims.insert("scp".into(), json!(["ok", 42]));
        let id = Identity::bearer("u", claims);
        assert_eq!(id.granted_scopes(), ["ok"]);
    }
}
