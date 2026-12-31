//! Bearer-token validation.
//!
//! [`BearerValidator`] is the pluggable seam: JWTs (`JwtValidator`, feature
//! `jwt`), RFC 7662 introspection (`IntrospectionValidator`), or anything
//! else that turns a token into an [`AuthPrincipal`].

use futures::future::BoxFuture;
use serde_json::{Map, Value};

use crate::error::AuthError;

/// A validated bearer principal: who the caller is, plus their scopes and the
/// full claim set. Serialized into the request's identity by the transport.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AuthPrincipal {
    /// The `sub` claim.
    pub subject: String,
    /// Granted scopes (parsed from the `scope` string or `scp` array claim).
    pub scopes: Vec<String>,
    /// The full validated claim set.
    pub claims: Map<String, Value>,
}

impl AuthPrincipal {
    /// The principal `subject` with the validated `claims`. Its scopes are
    /// read from the claims' `scope` string or `scp` array, the same way the
    /// bundled validators and the per-tool scope check read them.
    #[must_use]
    pub fn new(subject: impl Into<String>, claims: Map<String, Value>) -> Self {
        Self {
            subject: subject.into(),
            scopes: turbomcp_core::scopes::granted_by(|claim| claims.get(claim)),
            claims,
        }
    }

    /// Whether the principal holds every scope in `required`, matched
    /// exactly. A declared scope hierarchy doesn't apply here, though the
    /// per-tool scope check honours one; to check against a hierarchy, use
    /// [`turbomcp_core::scopes::satisfies`] with these scopes.
    #[must_use]
    pub fn has_scopes(&self, required: &[String]) -> bool {
        required.iter().all(|r| self.scopes.iter().any(|s| s == r))
    }
}

/// Validates a bearer token string, yielding an [`AuthPrincipal`].
pub trait BearerValidator: Send + Sync {
    /// Validate `token` (the raw value after `Bearer `).
    fn validate<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<AuthPrincipal, AuthError>>;

    /// The audiences this validator accepts, when it knows them. A
    /// `ResourceServer` checks its metadata's
    /// `resource` is among them. The default, empty, means unknown.
    fn audiences(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Parse a JWT `NumericDate` claim (RFC 7519 §2) as whole Unix epoch seconds,
/// rounding fractional values down toward earlier expiry.
///
/// Returns `None` for non-numeric values, negative numbers, or non-finite
/// floats. Useful for reading `exp` claims serialized as floating-point numbers
/// (for example `1700000000.5`) without silently treating them as non-expiring.
#[must_use]
pub fn numeric_date_floor(v: &Value) -> Option<u64> {
    let n = v.as_number()?;
    if let Some(seconds) = n.as_u64() {
        return Some(seconds);
    }
    let seconds = n.as_f64().filter(|s| s.is_finite() && *s >= 0.0)?;
    let whole = seconds.floor();
    // Past `u64::MAX` seconds is effectively never; Rust's saturating
    // float-to-int cast caps out-of-range values at `u64::MAX`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(whole.min(u64::MAX as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numeric_date_floor_handles_integers_and_fractions() {
        assert_eq!(numeric_date_floor(&json!(0)), Some(0));
        assert_eq!(
            numeric_date_floor(&json!(1_700_000_000)),
            Some(1_700_000_000)
        );
        assert_eq!(
            numeric_date_floor(&json!(1_700_000_000.0)),
            Some(1_700_000_000)
        );
        assert_eq!(
            numeric_date_floor(&json!(1_700_000_000.9)),
            Some(1_700_000_000)
        );
        assert_eq!(numeric_date_floor(&json!(0.9)), Some(0));
        assert_eq!(numeric_date_floor(&json!(u64::MAX)), Some(u64::MAX));
        assert_eq!(numeric_date_floor(&json!(1e30)), Some(u64::MAX));
    }

    #[test]
    fn numeric_date_floor_rejects_negative_and_non_numeric_values() {
        for bad in [
            json!(-1),
            json!(-0.1),
            json!("1700000000"),
            json!(null),
            json!(true),
            json!([]),
            json!({}),
        ] {
            assert_eq!(numeric_date_floor(&bad), None, "expected None for {bad}");
        }
    }
}
