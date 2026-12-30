//! JWKS sources — where the validator gets signing keys.
//!
//! [`JwkSource`] is the seam: [`StaticJwks`] holds a fixed key set (tests, or
//! servers that pin keys), and — behind the `http-jwks` feature — [`HttpJwks`]
//! fetches and caches a JWKS document from the authorization server's
//! `jwks_uri`.

use futures::future::BoxFuture;
use jsonwebtoken::DecodingKey;
use jsonwebtoken::jwk::{
    AlgorithmParameters, Jwk, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse,
};

use crate::error::AuthError;
use crate::keys::{Algorithm, VerifyingKey};

/// Resolves a verification key for a token, by its header `kid`.
pub trait JwkSource: Send + Sync {
    /// The key for `kid` (or the sole key when the source has exactly one
    /// and `kid` is absent). Async so HTTP-backed sources can fetch.
    fn verifying_key<'a>(
        &'a self,
        kid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<VerifyingKey, AuthError>>;

    /// The key for `kid` to verify an `alg` signature: a key whose JWK names
    /// another `alg` is not it (RFC 7517 §4.4). The bundled sources check;
    /// the default, for a source of your own, is
    /// [`verifying_key`](Self::verifying_key).
    fn verifying_key_for<'a>(
        &'a self,
        kid: Option<&'a str>,
        alg: Algorithm,
    ) -> BoxFuture<'a, Result<VerifyingKey, AuthError>> {
        let _ = alg;
        self.verifying_key(kid)
    }
}

/// Whether `published` (a JWK's `alg` parameter) matches `alg`.
fn matches_key_algorithm(published: KeyAlgorithm, alg: Algorithm) -> bool {
    matches!(
        (published, alg),
        (KeyAlgorithm::HS256, Algorithm::HS256)
            | (KeyAlgorithm::HS384, Algorithm::HS384)
            | (KeyAlgorithm::HS512, Algorithm::HS512)
            | (KeyAlgorithm::ES256, Algorithm::ES256)
            | (KeyAlgorithm::ES384, Algorithm::ES384)
            | (KeyAlgorithm::RS256, Algorithm::RS256)
            | (KeyAlgorithm::RS384, Algorithm::RS384)
            | (KeyAlgorithm::RS512, Algorithm::RS512)
            | (KeyAlgorithm::PS256, Algorithm::PS256)
            | (KeyAlgorithm::PS384, Algorithm::PS384)
            | (KeyAlgorithm::PS512, Algorithm::PS512)
            | (KeyAlgorithm::EdDSA, Algorithm::EdDSA)
    )
}

/// Whether `jwk` is permitted for signature verification by its `use` (RFC 7517
/// §4.2) and `key_ops` (§4.3) parameters.
fn usable_for_verify(jwk: &Jwk) -> bool {
    let signing_use = !matches!(
        jwk.common.public_key_use,
        Some(PublicKeyUse::Encryption | PublicKeyUse::Other(_))
    );
    let verify_op = jwk
        .common
        .key_operations
        .as_ref()
        .is_none_or(|ops| ops.contains(&KeyOperations::Verify));
    signing_use && verify_op
}

/// Key type family (`kty`) derived from a JWK's algorithm parameters, checked
/// even when the JWK omits `alg` to prevent cross-family algorithm confusion.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyFamily {
    Rsa,
    Ec,
    Okp,
    Oct,
    Unknown,
}

impl KeyFamily {
    fn of(params: &AlgorithmParameters) -> Self {
        match params {
            AlgorithmParameters::RSA(_) => Self::Rsa,
            AlgorithmParameters::EllipticCurve(_) => Self::Ec,
            AlgorithmParameters::OctetKeyPair(_) => Self::Okp,
            AlgorithmParameters::OctetKey(_) => Self::Oct,
            _ => Self::Unknown,
        }
    }

    fn matches(self, alg: Algorithm) -> bool {
        matches!(
            (self, alg),
            (
                Self::Rsa,
                Algorithm::RS256
                    | Algorithm::RS384
                    | Algorithm::RS512
                    | Algorithm::PS256
                    | Algorithm::PS384
                    | Algorithm::PS512
            ) | (Self::Ec, Algorithm::ES256 | Algorithm::ES384)
                | (Self::Okp, Algorithm::EdDSA)
                | (
                    Self::Oct,
                    Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
                )
        )
    }
}

/// Pre-compiled verification entry from a [`JwkSet`] so hot-path token
/// verification avoids re-parsing JWK parameters on every request.
struct CompiledJwk {
    kid: Option<String>,
    alg: Option<KeyAlgorithm>,
    family: KeyFamily,
    key: VerifyingKey,
}

struct CompiledJwks {
    keys: Vec<CompiledJwk>,
}

impl CompiledJwks {
    /// A set configured locally: every usable key, symmetric ones included.
    fn from_set(set: &JwkSet) -> Self {
        Self::compile(set, |_| true)
    }

    /// A set fetched from where an authorization server publishes it. A
    /// symmetric (`oct`) key there is public, so anyone could sign a token
    /// with it: it is dropped, whatever algorithms the validator allows.
    #[cfg(feature = "http-jwks")]
    fn from_published_set(set: &JwkSet) -> Self {
        Self::compile(set, |jwk| {
            !matches!(jwk.algorithm, AlgorithmParameters::OctetKey(_))
        })
    }

    fn compile(set: &JwkSet, keep: impl Fn(&Jwk) -> bool) -> Self {
        let keys = set
            .keys
            .iter()
            .filter(|jwk| usable_for_verify(jwk) && keep(jwk))
            .filter_map(|jwk| {
                let key = DecodingKey::from_jwk(jwk).ok()?;
                Some(CompiledJwk {
                    kid: jwk.common.key_id.clone(),
                    alg: jwk.common.key_algorithm,
                    family: KeyFamily::of(&jwk.algorithm),
                    key: VerifyingKey(key),
                })
            })
            .collect();
        Self { keys }
    }

    fn select(&self, kid: Option<&str>, alg: Option<Algorithm>) -> Option<VerifyingKey> {
        let matches_alg = |entry: &&CompiledJwk| {
            let family_ok = alg.is_none_or(|a| entry.family.matches(a));
            let alg_ok = match (entry.alg, alg) {
                (Some(published), Some(alg)) => matches_key_algorithm(published, alg),
                _ => true,
            };
            family_ok && alg_ok
        };
        match kid {
            Some(kid) => self
                .keys
                .iter()
                .filter(|entry| entry.kid.as_deref() == Some(kid))
                .find(matches_alg)
                .map(|entry| entry.key.clone()),
            None => {
                let mut candidates = self.keys.iter().filter(matches_alg);
                let first = candidates.next()?;
                if candidates.next().is_some() {
                    None
                } else {
                    Some(first.key.clone())
                }
            }
        }
    }
}

/// A fixed set of JWKs. Construct from a JWKS JSON document (the kind an
/// authorization server serves at its `jwks_uri`).
pub struct StaticJwks {
    compiled: CompiledJwks,
}

impl core::fmt::Debug for StaticJwks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaticJwks")
            .field("keys", &self.compiled.keys.len())
            .finish()
    }
}

impl StaticJwks {
    /// Parse a JWKS JSON document (`{ "keys": [ … ] }`).
    ///
    /// # Errors
    /// Returns [`AuthError::KeyUnavailable`] if the document doesn't parse.
    pub fn from_json(json: &str) -> Result<Self, AuthError> {
        let set: JwkSet = serde_json::from_str(json)
            .map_err(|e| AuthError::KeyUnavailable(format!("malformed JWKS: {e}")))?;
        Ok(Self {
            compiled: CompiledJwks::from_set(&set),
        })
    }

    /// Resolve `kid` (or the sole key) against this set.
    fn lookup(&self, kid: Option<&str>, alg: Option<Algorithm>) -> Result<VerifyingKey, AuthError> {
        self.compiled
            .select(kid, alg)
            .ok_or_else(|| AuthError::KeyUnavailable(format!("no JWK for kid {kid:?}")))
    }
}

impl JwkSource for StaticJwks {
    fn verifying_key<'a>(
        &'a self,
        kid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<VerifyingKey, AuthError>> {
        Box::pin(async move { self.lookup(kid, None) })
    }

    fn verifying_key_for<'a>(
        &'a self,
        kid: Option<&'a str>,
        alg: Algorithm,
    ) -> BoxFuture<'a, Result<VerifyingKey, AuthError>> {
        Box::pin(async move { self.lookup(kid, Some(alg)) })
    }
}

#[cfg(feature = "http-jwks")]
#[cfg_attr(docsrs, doc(cfg(feature = "http-jwks")))]
pub use http::HttpJwks;

#[cfg(feature = "http-jwks")]
#[cfg_attr(docsrs, doc(cfg(feature = "http-jwks")))]
mod http {
    use parking_lot::RwLock;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use futures::future::BoxFuture;
    use jsonwebtoken::jwk::JwkSet;

    use super::{CompiledJwks, JwkSource};
    use crate::error::AuthError;
    use crate::keys::{Algorithm, VerifyingKey};

    /// Fetches a JWKS document from an authorization server's `jwks_uri` and
    /// caches it for `ttl`. A `kid` miss forces one refresh (key rotation),
    /// rate-limited by a cooldown, before giving up.
    ///
    /// Only asymmetric keys are kept: a symmetric (`oct`) key in a published
    /// set is readable by anyone, who could then sign tokens with it. Give a
    /// shared secret to [`StaticJwks`](super::StaticJwks) instead.
    pub struct HttpJwks {
        jwks_uri: String,
        client: reqwest::Client,
        ttl: Duration,
        refresh_cooldown: Duration,
        stale_if_error: Duration,
        cache: RwLock<Option<Cached>>,
        refresh: tokio::sync::Mutex<Option<(Instant, String)>>,
        policy: crate::NetworkPolicy,
    }

    impl core::fmt::Debug for HttpJwks {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("HttpJwks")
                .field("ttl", &self.ttl)
                .field("refresh_cooldown", &self.refresh_cooldown)
                .field(
                    "cached_keys",
                    &self.cache.read().as_ref().map(|c| c.set.keys.len()),
                )
                .finish_non_exhaustive()
        }
    }

    #[test]
    fn debug_does_not_expose_the_jwks_url() {
        let source = HttpJwks::new(
            "https://example.org/keys?token=secret",
            Duration::from_secs(1),
        );
        assert!(!format!("{source:?}").contains("secret"));
    }

    struct Cached {
        /// Pre-compiled and shared, so validation reads without parsing or copying.
        set: Arc<CompiledJwks>,
        fetched: Instant,
    }

    impl HttpJwks {
        /// The default floor between `kid`-miss refreshes. Short enough that a
        /// rotation is picked up promptly, long enough that a flood of unknown
        /// `kid`s can't be turned into a flood of upstream fetches.
        pub const DEFAULT_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

        /// How long past its TTL a set keeps serving when the issuer can't be
        /// reached, by default.
        pub const DEFAULT_STALE_IF_ERROR: Duration = Duration::from_secs(60 * 60);

        /// A source backed by `jwks_uri`, caching for `ttl` (e.g. 1 hour).
        ///
        /// # Panics
        /// If the TLS backend can't initialize, which the HTTP client needs.
        /// Use [`try_new`](Self::try_new) to handle initialization errors.
        #[must_use]
        pub fn new(jwks_uri: impl Into<String>, ttl: Duration) -> Self {
            Self::try_new(jwks_uri, ttl).expect("HTTP client initialization")
        }

        /// Fallible counterpart to [`new`](Self::new).
        ///
        /// # Errors
        /// [`AuthError::KeyUnavailable`] if the HTTP client can't be initialized.
        pub fn try_new(jwks_uri: impl Into<String>, ttl: Duration) -> Result<Self, AuthError> {
            let policy = crate::NetworkPolicy::default();
            let client = policy
                .http_client()
                .map_err(|e| AuthError::KeyUnavailable(e.to_string()))?;
            Ok(Self {
                jwks_uri: jwks_uri.into(),
                client,
                ttl,
                refresh_cooldown: Self::DEFAULT_REFRESH_COOLDOWN,
                stale_if_error: Self::DEFAULT_STALE_IF_ERROR,
                cache: RwLock::new(None),
                refresh: tokio::sync::Mutex::new(None),
                policy,
            })
        }

        /// Override how often a `kid` miss may force a refresh.
        ///
        /// The trade-off is rotation latency against upstream load: a token
        /// signed with a key newer than the cache is rejected until a refresh
        /// is allowed. `Duration::ZERO` refreshes on every miss — only sane
        /// when the `jwks_uri` is local or the caller is already trusted.
        #[must_use]
        pub fn with_refresh_cooldown(mut self, cooldown: Duration) -> Self {
            self.refresh_cooldown = cooldown;
            self
        }

        /// Keep serving a set for up to `grace` past its TTL while the
        /// issuer can't be reached (default 1 hour), instead of failing
        /// every token the moment the TTL passes during an outage. Keys
        /// rotate on the issuer's schedule, not on ours: a set that was
        /// right an hour ago is right for every token not signed with a
        /// key minted since. `Duration::ZERO` turns this off.
        #[must_use]
        pub fn with_stale_if_error(mut self, grace: Duration) -> Self {
            self.stale_if_error = grace;
            self
        }

        /// The cached set if it is younger than `max_age`.
        fn cached_within(&self, max_age: Duration) -> Option<Arc<CompiledJwks>> {
            let guard = self.cache.read();
            guard
                .as_ref()
                .filter(|c| c.fetched.elapsed() < max_age)
                .map(|c| Arc::clone(&c.set))
        }

        /// Configure outbound network policy and a redirect-disabled HTTP client.
        ///
        /// Builds a fresh HTTP client, so set the policy first: a client set
        /// earlier (`with_customized_http_client`) is replaced.
        ///
        /// # Errors
        /// Returns an error if HTTP initialization fails.
        pub fn with_network_policy(
            mut self,
            policy: crate::NetworkPolicy,
        ) -> Result<Self, AuthError> {
            self.client = policy
                .http_client()
                .map_err(|e| AuthError::KeyUnavailable(e.to_string()))?;
            self.policy = policy;
            Ok(self)
        }

        /// Customize the HTTP client (TLS roots, client certs, headers) while
        /// preserving the active [`NetworkPolicy`](crate::NetworkPolicy)'s
        /// redirect, proxy, and DNS defenses.
        ///
        /// # Errors
        /// [`AuthError::KeyUnavailable`] if the HTTP client can't be built.
        pub fn with_customized_http_client(
            mut self,
            customize: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
        ) -> Result<Self, AuthError> {
            self.client = self
                .policy
                .build_http_client(customize)
                .map_err(|e| AuthError::KeyUnavailable(e.to_string()))?;
            Ok(self)
        }

        async fn fetch(&self) -> Result<Arc<CompiledJwks>, AuthError> {
            let response = self
                .policy
                .send(&self.client, self.client.get(&self.jwks_uri))
                .await
                .map_err(|e| AuthError::Unavailable(format!("JWKS fetch failed: {e}")))?;
            if !response.status().is_success() {
                return Err(AuthError::Unavailable(format!(
                    "JWKS HTTP {}",
                    response.status()
                )));
            }
            let set: JwkSet = serde_json::from_slice(
                &self
                    .policy
                    .body(response)
                    .await
                    .map_err(AuthError::Unavailable)?,
            )
            .map_err(|e| AuthError::Unavailable(format!("JWKS decode failed: {e}")))?;
            let compiled = CompiledJwks::from_published_set(&set);
            if compiled.keys.is_empty() {
                // The issuer answered: it has withdrawn every key, or publishes
                // only keys this build can't verify with. Either way that set
                // replaces the cached one, so tokens are refused from now on.
                // Treated as an outage, the old keys would go on verifying
                // through the whole stale window.
                tracing::warn!(
                    published = set.keys.len(),
                    "the JWKS has no usable verification key; refusing every token"
                );
            }
            let set = Arc::new(compiled);
            *self.cache.write() = Some(Cached {
                set: Arc::clone(&set),
                fetched: Instant::now(),
            });
            Ok(set)
        }

        async fn key_set(&self, force: bool) -> Result<(Arc<CompiledJwks>, bool), AuthError> {
            // A `kid` is attacker-chosen — it is read from the token header
            // before any signature is verified — so an unconditional refresh on
            // every miss lets an unauthenticated caller drive one upstream
            // fetch per request. The cooldown bounds that: within it, the
            // forced path is served the cached set and simply fails to find the
            // key, which is the same answer at no cost to the authorization
            // server.
            let max_age = if force {
                self.refresh_cooldown
            } else {
                self.ttl
            };
            if let Some(set) = self.cached_within(max_age) {
                return Ok((set, false));
            }
            // Expired, not forced: while one caller refreshes, the rest go on
            // with the set they have (stale-while-revalidate) rather than
            // queueing behind a fetch that may take the policy's whole
            // timeout. On a forced refresh (unknown `kid`, attacker-chosen),
            // never block behind an already-running refresh and fall back to
            // the warm cached set on fetch failure so forged `kid`s answer
            // `401 invalid_token`, not `503 Service Unavailable`.
            let warm = self.cached_within(self.ttl.saturating_add(self.stale_if_error));
            let stale = (!force).then(|| warm.clone()).flatten();
            let mut last_failure = match (&stale, self.refresh.try_lock()) {
                (_, Ok(guard)) => guard,
                (Some(set), Err(_)) => return Ok((Arc::clone(set), false)),
                (None, Err(_)) if force => {
                    if let Some(set) = warm {
                        return Ok((set, false));
                    }
                    self.refresh.lock().await
                }
                (None, Err(_)) => self.refresh.lock().await,
            };
            // Recheck after joining the in-flight refresh. Only one caller
            // contacts the issuer, including cold-cache and expiry bursts.
            if let Some(set) = self.cached_within(max_age) {
                return Ok((set, false));
            }
            if let Some((at, error)) = &*last_failure
                && at.elapsed() < self.refresh_cooldown
            {
                if let Some(set) = stale.or_else(|| force.then_some(warm).flatten()) {
                    return Ok((set, false));
                }
                return Err(AuthError::Unavailable(error.clone()));
            }
            match self.fetch().await {
                Ok(set) => {
                    *last_failure = None;
                    Ok((set, true))
                }
                Err(error) => {
                    *last_failure = Some((Instant::now(), error.to_string()));
                    match stale.or_else(|| force.then_some(warm).flatten()) {
                        Some(set) => {
                            tracing::warn!(%error, "JWKS refresh failed; serving the last good set");
                            Ok((set, true))
                        }
                        None => Err(error),
                    }
                }
            }
        }
    }

    impl HttpJwks {
        async fn key_for(
            &self,
            kid: Option<&str>,
            alg: Option<Algorithm>,
        ) -> Result<VerifyingKey, AuthError> {
            // Try the cache, then force one refresh on a miss (rotation).
            // Skip the forced retry if the first lookup already hit upstream,
            // so `ttl = 0` + `refresh_cooldown = 0` never double-fetches.
            for force in [false, true] {
                let (set, fetched) = self.key_set(force).await?;
                if let Some(key) = set.select(kid, alg) {
                    return Ok(key);
                }
                if fetched {
                    break;
                }
            }
            Err(AuthError::KeyUnavailable(format!("no JWK for kid {kid:?}")))
        }
    }

    impl JwkSource for HttpJwks {
        fn verifying_key<'a>(
            &'a self,
            kid: Option<&'a str>,
        ) -> BoxFuture<'a, Result<VerifyingKey, AuthError>> {
            Box::pin(self.key_for(kid, None))
        }

        fn verifying_key_for<'a>(
            &'a self,
            kid: Option<&'a str>,
            alg: Algorithm,
        ) -> BoxFuture<'a, Result<VerifyingKey, AuthError>> {
            Box::pin(self.key_for(kid, Some(alg)))
        }
    }
}
