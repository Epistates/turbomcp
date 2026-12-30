//! JWT access tokens: [`JwtValidator`] verifies the signature against a
//! [`JwkSource`](crate::JwkSource) and, per the MCP authorization spec's
//! MUSTs, binds the `aud` claim to this resource and checks `iss` and `exp`.
//! [`IssuerValidators`] routes among independent authorization servers.

use futures::future::BoxFuture;
use jsonwebtoken::{TokenData, Validation, decode, decode_header};

use crate::keys::Algorithm;
use serde_json::{Map, Value};

use crate::error::AuthError;
use crate::jwks::JwkSource;
use crate::validator::{AuthPrincipal, BearerValidator};

/// A JWT resource-server validator: signature (via JWKS) + `aud` binding +
/// `iss` + `exp`, per the MCP authorization spec.
#[derive(Debug)]
pub struct JwtValidator<S> {
    source: S,
    audiences: Vec<String>,
    issuers: Vec<String>,
    algorithms: Vec<Algorithm>,
    leeway: u64,
    access_token_typ: bool,
    /// Pre-built `Validation` structs per accepted algorithm so hot-path
    /// token verification avoids allocating `HashSet`s and cloning `aud`/`iss`/
    /// required-claim strings on every request.
    validations: Vec<(Algorithm, Validation)>,
}

fn build_validations(
    algorithms: &[Algorithm],
    audiences: &[String],
    issuers: &[String],
    leeway: u64,
) -> Vec<(Algorithm, Validation)> {
    algorithms
        .iter()
        .copied()
        .map(|alg| {
            let mut validation = Validation::new(alg.to_jwt_all());
            validation.set_audience(audiences);
            validation.set_issuer(issuers);
            validation.leeway = leeway;
            validation.validate_nbf = true;
            // `exp` is required and validated by default; demand it explicitly so a
            // token without it is rejected rather than treated as non-expiring.
            validation.set_required_spec_claims(&["exp", "aud", "iss"]);
            (alg, validation)
        })
        .collect()
}

impl<S: JwkSource> JwtValidator<S> {
    /// A validator keyed by `source`, requiring tokens whose `aud` includes
    /// `audience` (this resource's canonical URI) and whose `iss` is `issuer`.
    /// Defaults to RS256 with 60s clock-skew leeway.
    #[must_use]
    pub fn new(source: S, audience: impl Into<String>, issuer: impl Into<String>) -> Self {
        let audiences = vec![audience.into()];
        let issuers = vec![issuer.into()];
        let algorithms = vec![Algorithm::RS256];
        let leeway = 60;
        let validations = build_validations(&algorithms, &audiences, &issuers, leeway);
        Self {
            source,
            audiences,
            issuers,
            algorithms,
            leeway,
            access_token_typ: false,
            validations,
        }
    }

    fn rebuild_validations(&mut self) {
        self.validations = build_validations(
            &self.algorithms,
            &self.audiences,
            &self.issuers,
            self.leeway,
        );
    }

    /// Accept only tokens typed as access tokens (RFC 9068 §4: `typ` is
    /// `at+jwt`, which "resource servers MUST verify"), so an ID token or any
    /// other JWT the same issuer signs can't be presented as one. Off by
    /// default, since many authorization servers don't type their access
    /// tokens; turn it on where yours does.
    #[must_use]
    pub fn with_access_token_type_required(mut self) -> Self {
        self.access_token_typ = true;
        self
    }

    /// Accept additional audiences (e.g. a legacy URI alongside the canonical).
    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audiences.push(audience.into());
        self.rebuild_validations();
        self
    }

    /// Accept another issuer using the same trusted signing keys.
    /// Every key in this validator is trusted to speak for every listed issuer.
    /// Use [`IssuerValidators`] for independent authorization servers.
    #[must_use]
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuers.push(issuer.into());
        self.rebuild_validations();
        self
    }

    /// Set the accepted signature algorithms (default `[RS256]`).
    #[must_use]
    pub fn with_algorithms(mut self, algorithms: Vec<Algorithm>) -> Self {
        self.algorithms = algorithms;
        self.rebuild_validations();
        self
    }

    /// Set the clock-skew leeway in seconds (default 60).
    #[must_use]
    pub fn with_leeway(mut self, seconds: u64) -> Self {
        self.leeway = seconds;
        self.rebuild_validations();
        self
    }

    async fn validate_inner(&self, token: &str) -> Result<AuthPrincipal, AuthError> {
        if token.len() > 64 * 1024 {
            return Err(AuthError::InvalidToken("token exceeds byte limit".into()));
        }
        let header = decode_header(token)
            .map_err(|e| AuthError::InvalidToken(format!("bad header: {e}")))?;
        let Some((alg, validation)) = Algorithm::from_jwt(header.alg)
            .and_then(|a| self.validations.iter().find(|(v_alg, _)| *v_alg == a))
        else {
            return Err(AuthError::InvalidToken(format!(
                "algorithm {:?} not accepted",
                header.alg
            )));
        };
        if self.access_token_typ
            && !header.typ.as_deref().is_some_and(|typ| {
                typ.eq_ignore_ascii_case("at+jwt") || typ.eq_ignore_ascii_case("application/at+jwt")
            })
        {
            return Err(AuthError::InvalidToken(
                "not typed as an access token (at+jwt)".into(),
            ));
        }
        let key = self
            .source
            .verifying_key_for(header.kid.as_deref(), *alg)
            .await?;

        let data: TokenData<Map<String, Value>> = decode(token, &key.0, validation)
            .map_err(|e| AuthError::InvalidToken(format!("verification failed: {e}")))?;
        principal_from_claims(data.claims)
    }
}

impl<S: JwkSource> BearerValidator for JwtValidator<S> {
    fn validate<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<AuthPrincipal, AuthError>> {
        Box::pin(self.validate_inner(token))
    }

    fn audiences(&self) -> Vec<String> {
        self.audiences.clone()
    }
}

/// Build a principal from a validated claim set: a non-empty `sub` is
/// required (an empty one would make every token carrying it one principal);
/// scopes come from the space-delimited `scope` string (RFC 8693) or the `scp`
/// array.
fn principal_from_claims(claims: Map<String, Value>) -> Result<AuthPrincipal, AuthError> {
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .filter(|sub| !sub.is_empty())
        .ok_or_else(|| AuthError::InvalidToken("token has no `sub` claim".to_owned()))?
        .to_owned();
    Ok(AuthPrincipal::new(subject, claims))
}

#[derive(serde::Deserialize)]
struct IssOnly {
    iss: String,
}

/// Explicit issuer-to-validator routing for independent authorization servers.
/// Unverified claims only select an already configured validator; they never
/// supply a discovery URL or authorize a request.
#[derive(Default)]
pub struct IssuerValidators(
    std::collections::BTreeMap<String, std::sync::Arc<dyn BearerValidator>>,
);

impl core::fmt::Debug for IssuerValidators {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("IssuerValidators")
            .field("issuers", &self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl IssuerValidators {
    /// Add a validator with its own key source, audience, and issuer validation.
    #[must_use]
    pub fn with_issuer(
        mut self,
        issuer: impl Into<String>,
        validator: std::sync::Arc<dyn BearerValidator>,
    ) -> Self {
        self.0.insert(issuer.into(), validator);
        self
    }
}
impl BearerValidator for IssuerValidators {
    fn validate<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<AuthPrincipal, AuthError>> {
        Box::pin(async move {
            if token.len() > 64 * 1024 {
                return Err(AuthError::InvalidToken("token exceeds byte limit".into()));
            }
            let untrusted =
                jsonwebtoken::dangerous::insecure_decode::<IssOnly>(token).map_err(|_| {
                    AuthError::InvalidToken("invalid JWT envelope or missing issuer".into())
                })?;
            let issuer = untrusted.claims.iss.as_str();
            let validator = self
                .0
                .get(issuer)
                .ok_or_else(|| AuthError::InvalidToken("untrusted issuer".into()))?;
            let principal = validator.validate(token).await?;
            if principal.claims.get("iss").and_then(Value::as_str) != Some(issuer) {
                return Err(AuthError::InvalidToken("validated issuer mismatch".into()));
            }
            Ok(principal)
        })
    }

    fn audiences(&self) -> Vec<String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for aud in self.0.values().flat_map(|v| v.audiences()) {
            if seen.insert(aud.clone()) {
                out.push(aud);
            }
        }
        out
    }
}
