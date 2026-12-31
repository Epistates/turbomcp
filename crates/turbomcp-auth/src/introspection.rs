//! Opaque access tokens, validated by asking the authorization server
//! (RFC 7662 OAuth 2.0 Token Introspection; feature `introspection`).
//!
//! A JWT carries its own proof; an opaque token is a handle only its issuer
//! can read. [`IntrospectionValidator`] posts it to the authorization
//! server's introspection endpoint, authenticated as this resource server,
//! and accepts it only if the answer is `active` and was issued for this
//! resource: "MCP servers MUST validate that access tokens were issued
//! specifically for them as the intended audience", so an answer naming no
//! audience, or another one, is refused. `iss`, `exp` and `nbf` are checked
//! too where present (and `iss` required when configured).
//!
//! Every call that misses the cache is a round trip, so answers are cached,
//! keyed by a SHA-256 of the token (never the token itself), for a short
//! time and never past the token's own `exp`. The trade is revocation
//! latency: a token revoked at the authorization server is honoured here for
//! up to that long ("the protected resource ... MAY cache the response"
//! with exactly this caveat, RFC 7662 §4). `with_cache_ttl(Duration::ZERO)` asks
//! every time.
//!
//! Failure closes: an endpoint that can't be reached, answers an error, or
//! answers something that isn't an introspection response rejects the token.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::NetworkPolicy;
use crate::error::AuthError;
use crate::validator::{AuthPrincipal, BearerValidator};

/// How the resource server authenticates to the introspection endpoint ("the
/// protected resource MUST also be authenticated", RFC 7662 §2.1).
#[derive(Clone)]
#[non_exhaustive]
pub enum ClientAuth {
    /// HTTP Basic with the form-encoded client id and secret
    /// (`client_secret_basic`, RFC 6749 §2.3.1): the default most servers
    /// expect.
    Basic {
        /// The resource server's client id.
        client_id: String,
        /// Its client secret, wiped from memory when dropped.
        client_secret: Zeroizing<String>,
    },
    /// The client id and secret in the form body (`client_secret_post`).
    Post {
        /// The resource server's client id.
        client_id: String,
        /// Its client secret, wiped from memory when dropped.
        client_secret: Zeroizing<String>,
    },
    /// A bearer token of the resource server's own, wiped from memory when
    /// dropped.
    Bearer(Zeroizing<String>),
}

impl ClientAuth {
    /// `client_secret_basic`.
    #[must_use]
    pub fn basic(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self::Basic {
            client_id: client_id.into(),
            client_secret: Zeroizing::new(client_secret.into()),
        }
    }

    /// `client_secret_post`.
    #[must_use]
    pub fn post(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self::Post {
            client_id: client_id.into(),
            client_secret: Zeroizing::new(client_secret.into()),
        }
    }

    /// A bearer token.
    #[must_use]
    pub fn bearer(token: impl Into<String>) -> Self {
        Self::Bearer(Zeroizing::new(token.into()))
    }
}

impl core::fmt::Debug for ClientAuth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Basic { client_id, .. } => f
                .debug_struct("Basic")
                .field("client_id", client_id)
                .finish_non_exhaustive(),
            Self::Post { client_id, .. } => f
                .debug_struct("Post")
                .field("client_id", client_id)
                .finish_non_exhaustive(),
            Self::Bearer(_) => f.write_str("Bearer(..)"),
        }
    }
}

/// One call to the endpoint, and its answer: every request for the same
/// token that arrives while it runs shares it, a failure included.
type Flight = tokio::sync::OnceCell<Result<AuthPrincipal, AuthError>>;

#[derive(Clone)]
struct Cached {
    principal: AuthPrincipal,
    /// The token's own `exp`, which bounds the entry whatever the cache's TTL.
    exp: Option<u64>,
}

/// A [`BearerValidator`] for opaque tokens, by RFC 7662 introspection.
///
/// ```no_run
/// # use turbomcp_auth::{ClientAuth, IntrospectionValidator};
/// let validator = IntrospectionValidator::new(
///     "https://auth.example.com/oauth2/introspect",
///     "https://mcp.example.com",
///     ClientAuth::basic("mcp-server", "secret-from-your-vault"),
/// )
/// .with_required_issuer("https://auth.example.com");
/// # #[cfg(feature = "resource-server")]
/// # {
/// use turbomcp_auth::{ResourceMetadata, ResourceServer};
/// let resource_server = ResourceServer::new(
///     validator,
///     ResourceMetadata::new("https://mcp.example.com", ["https://auth.example.com"]),
///     "https://mcp.example.com/.well-known/oauth-protected-resource",
/// );
/// # }
/// ```
///
/// Every token it hasn't seen costs one call to the endpoint, and a caller
/// needs no credentials to send a new one each time. At most
/// [`MAX_IN_FLIGHT`](Self::MAX_IN_FLIGHT) calls run at
/// once, but their rate is the caller's. Serve it behind a per-address limit
/// that runs before authentication (`HttpConfig::with_ip_rate_limiter` in
/// `turbomcp-transport-http`) so the authorization server isn't paying for
/// whoever can reach this one.
///
/// The principal is the answer's `sub`; without one, its `username` (the
/// resource owner, RFC 7662 §2.2), so the users of one client stay apart; and
/// for a client-credentials token that names no user, its `client_id`: the
/// identifier RFC 9068 §2.2 has a JWT access token carry in `sub` for one, so
/// a client is the same principal however its token is checked. Either way it is
/// [keyed apart from users](turbomcp_core::Identity::is_client), so a
/// client whose id reads as a user's `sub` doesn't share what that user
/// owns, even where the authorization server lets clients choose their own
/// ids (RFC 9068 §5).
pub struct IntrospectionValidator {
    endpoint: String,
    auth: ClientAuth,
    audiences: Vec<String>,
    issuers: Vec<String>,
    leeway: u64,
    cache_ttl: Duration,
    cache: moka::sync::Cache<[u8; 32], Cached>,
    /// Tokens the endpoint called inactive or this resource refused, by
    /// digest, for [`NEGATIVE_TTL`](Self::NEGATIVE_TTL): replaying one costs
    /// nothing upstream.
    rejected: moka::sync::Cache<[u8; 32], ()>,
    /// Bounds introspection calls in flight: each request carrying an
    /// unknown token costs one, and those are what an unauthenticated caller
    /// controls.
    in_flight: Arc<tokio::sync::Semaphore>,
    /// The calls in flight, by token digest: concurrent misses for the same
    /// token share one call and its answer, so an endpoint that is down is
    /// asked once, not once per request in turn.
    flights: Mutex<HashMap<[u8; 32], Weak<Flight>>>,
    client: reqwest::Client,
    policy: NetworkPolicy,
}

impl core::fmt::Debug for IntrospectionValidator {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("IntrospectionValidator")
            .field(
                "endpoint",
                &crate::network::sanitize_url_for_debug(&self.endpoint),
            )
            .field("auth", &self.auth)
            .field("audiences", &self.audiences)
            .field("issuers", &self.issuers)
            .field("cache_ttl", &self.cache_ttl)
            .finish_non_exhaustive()
    }
}

impl IntrospectionValidator {
    /// How long an answer is reused by default.
    pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(60);
    /// How many answers the cache holds.
    pub const CACHE_CAPACITY: u64 = 10_000;
    /// How long a rejected token stays rejected without asking again.
    pub const NEGATIVE_TTL: Duration = Duration::from_secs(30);
    /// How many introspection calls may be in flight at once; requests
    /// beyond it wait their turn rather than multiplying the load on the
    /// authorization server.
    pub const MAX_IN_FLIGHT: usize = 64;

    /// Maximum time a request waits for an introspection concurrency slot
    /// before returning `503 Service Unavailable`.
    pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

    /// Introspect at `endpoint`, authenticated with `auth`, accepting tokens
    /// issued for `audience` (this resource's canonical URI).
    ///
    /// # Panics
    /// If the TLS backend can't initialize, which the HTTP client needs. Use
    /// [`try_new`](Self::try_new) to handle initialization errors without panicking.
    #[must_use]
    pub fn new(endpoint: impl Into<String>, audience: impl Into<String>, auth: ClientAuth) -> Self {
        Self::try_new(endpoint, audience, auth).expect("HTTP client initialization")
    }

    /// Fallible counterpart to [`new`](Self::new).
    ///
    /// # Errors
    /// [`AuthError::KeyUnavailable`] if the HTTP client can't be initialized.
    pub fn try_new(
        endpoint: impl Into<String>,
        audience: impl Into<String>,
        auth: ClientAuth,
    ) -> Result<Self, AuthError> {
        let policy = NetworkPolicy::default();
        let client = policy
            .http_client()
            .map_err(|e| AuthError::KeyUnavailable(e.to_string()))?;
        Ok(Self {
            endpoint: endpoint.into(),
            auth,
            audiences: vec![audience.into()],
            issuers: Vec::new(),
            leeway: 60,
            cache_ttl: Self::DEFAULT_CACHE_TTL,
            cache: Self::build_cache(Self::DEFAULT_CACHE_TTL),
            rejected: moka::sync::Cache::builder()
                .max_capacity(Self::CACHE_CAPACITY)
                .time_to_live(Self::NEGATIVE_TTL)
                .build(),
            in_flight: Arc::new(tokio::sync::Semaphore::new(Self::MAX_IN_FLIGHT)),
            flights: Mutex::new(HashMap::new()),
            client,
            policy,
        })
    }

    fn build_cache(ttl: Duration) -> moka::sync::Cache<[u8; 32], Cached> {
        moka::sync::Cache::builder()
            .max_capacity(Self::CACHE_CAPACITY)
            .time_to_live(ttl.max(Duration::from_millis(1)))
            .build()
    }

    /// Accept tokens issued for this audience too.
    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audiences.push(audience.into());
        self
    }

    /// Require the answer's `iss` to be `issuer` (or another required one).
    /// Without any, `iss` isn't checked: RFC 7662 makes it optional, and the
    /// endpoint is the issuer's own.
    #[must_use]
    pub fn with_required_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuers.push(issuer.into());
        self
    }

    /// Clock-skew leeway for `exp` and `nbf`, in seconds (default 60).
    #[must_use]
    pub fn with_leeway(mut self, seconds: u64) -> Self {
        self.leeway = seconds;
        self
    }

    /// Reuse an answer for up to `ttl` (default 60 s), never past the token's
    /// `exp`; a refusal is reused for at most [`NEGATIVE_TTL`](Self::NEGATIVE_TTL).
    /// `Duration::ZERO` introspects every request.
    #[must_use]
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self.cache = Self::build_cache(ttl);
        self.rejected = moka::sync::Cache::builder()
            .max_capacity(Self::CACHE_CAPACITY)
            .time_to_live(ttl.min(Self::NEGATIVE_TTL).max(Duration::from_millis(1)))
            .build();
        self
    }

    /// Reach the endpoint under `policy` (default: [`NetworkPolicy::default`],
    /// which allows a private authorization server, since the URL is the
    /// operator's own).
    ///
    /// Builds a fresh HTTP client, so set the policy first: a client set
    /// earlier (`with_customized_http_client`) is replaced.
    ///
    /// # Errors
    /// [`AuthError::KeyUnavailable`] if the HTTP client can't be built.
    pub fn with_network_policy(mut self, policy: NetworkPolicy) -> Result<Self, AuthError> {
        self.client = policy
            .http_client()
            .map_err(|e| AuthError::KeyUnavailable(e.to_string()))?;
        self.policy = policy;
        Ok(self)
    }

    /// Customize the HTTP client (TLS roots, client certs, headers) while
    /// preserving the active [`NetworkPolicy`]'s redirect, proxy, and DNS
    /// defenses.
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

    fn cached_answer(&self, key: &[u8; 32]) -> Option<Result<AuthPrincipal, AuthError>> {
        if self.cache_ttl.is_zero() {
            return None;
        }
        if let Some(cached) = self.cache.get(key) {
            if cached
                .exp
                .is_none_or(|exp| exp.saturating_add(self.leeway) > now())
            {
                return Some(Ok(cached.principal));
            }
            self.cache.invalidate(key);
        }
        if self.rejected.contains_key(key) {
            return Some(Err(AuthError::InvalidToken(
                "the token was refused recently".into(),
            )));
        }
        None
    }

    /// The call in flight for `key`, joined or started.
    fn flight(&self, key: [u8; 32]) -> Arc<Flight> {
        let mut map = self.flights.lock();
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        // Only sweep dead entries when the table grows far past normal
        // concurrency (and only if it is a power-of-two boundary) to avoid
        // O(N^2) lock scans under bursts of unique bogus tokens.
        if map.len() >= 1024 && map.len().is_power_of_two() {
            map.retain(|_, w| w.strong_count() > 0);
        }
        let flight = Arc::new(Flight::new());
        if map.len() < 4096 {
            map.insert(key, Arc::downgrade(&flight));
        }
        flight
    }

    /// Retire `flight`, which has its answer: a request after it asks
    /// afresh, or finds what it cached.
    fn landed(&self, key: &[u8; 32], flight: &Arc<Flight>) {
        let mut map = self.flights.lock();
        if map
            .get(key)
            .is_some_and(|w| core::ptr::eq(w.as_ptr(), Arc::as_ptr(flight)))
        {
            map.remove(key);
        }
    }

    async fn validate_inner(&self, token: &str) -> Result<AuthPrincipal, AuthError> {
        if token.len() > 64 * 1024 {
            return Err(AuthError::InvalidToken("token exceeds byte limit".into()));
        }
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if let Some(answer) = self.cached_answer(&key) {
            return answer;
        }
        let flight = self.flight(key);
        // Should the request asking be dropped, the next one waiting asks.
        let answer = flight.get_or_init(|| self.ask(token, key)).await.clone();
        self.landed(&key, &flight);
        answer
    }

    /// Ask the endpoint about `token`, unless an answer landed since the
    /// request looked, and remember what it says.
    async fn ask(&self, token: &str, key: [u8; 32]) -> Result<AuthPrincipal, AuthError> {
        if let Some(answer) = self.cached_answer(&key) {
            return answer;
        }
        let claims = {
            let _turn = tokio::time::timeout(Self::ACQUIRE_TIMEOUT, self.in_flight.acquire())
                .await
                .map_err(|_| {
                    AuthError::Unavailable("introspection concurrency limit reached".into())
                })?
                .map_err(|_| AuthError::Unavailable("introspection closed".into()))?;
            self.introspect(token).await?
        };
        let (principal, exp) = match self.accept(claims) {
            Ok(accepted) => accepted,
            Err(e) => {
                // Only a definite answer about the token is remembered; an
                // unreachable endpoint (`introspect`'s error) is not.
                if !self.cache_ttl.is_zero() {
                    self.rejected.insert(key, ());
                }
                return Err(e);
            }
        };
        if !self.cache_ttl.is_zero() {
            self.cache.insert(
                key,
                Cached {
                    principal: principal.clone(),
                    exp,
                },
            );
        }
        Ok(principal)
    }

    /// Post the token and read the answer (RFC 7662 §2.1–2.2).
    async fn introspect(&self, token: &str) -> Result<Map<String, Value>, AuthError> {
        let mut form = vec![("token", token), ("token_type_hint", "access_token")];
        let mut request = self
            .client
            .post(&self.endpoint)
            .header(reqwest::header::ACCEPT, "application/json");
        match &self.auth {
            ClientAuth::Basic {
                client_id,
                client_secret,
            } => {
                // RFC 6749 §2.3.1: each part form-encoded before Base64.
                let encode = |s: &str| Zeroizing::new(crate::network::form_urlencode(s));
                let credentials = Zeroizing::new(format!(
                    "{}:{}",
                    encode(client_id).as_str(),
                    encode(client_secret).as_str()
                ));
                let basic = Zeroizing::new(
                    base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes()),
                );
                let header = Zeroizing::new(format!("Basic {}", basic.as_str()));
                request = request.header(reqwest::header::AUTHORIZATION, header.as_str());
            }
            ClientAuth::Post {
                client_id,
                client_secret,
            } => {
                form.push(("client_id", client_id));
                form.push(("client_secret", client_secret));
            }
            ClientAuth::Bearer(bearer) => request = request.bearer_auth(bearer.as_str()),
        }
        let unavailable = |e: String| AuthError::Unavailable(format!("introspection: {e}"));
        let response = self
            .policy
            .send(&self.client, request.form(&form))
            .await
            .map_err(unavailable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(unavailable(format!("HTTP {status}")));
        }
        let body = self.policy.body(response).await.map_err(unavailable)?;
        match serde_json::from_slice(&body) {
            Ok(Value::Object(claims)) => Ok(claims),
            _ => Err(unavailable("the answer is not a JSON object".into())),
        }
    }

    /// Hold an introspection answer to this resource: active, for this
    /// audience, from a required issuer, within its validity window.
    fn accept(
        &self,
        claims: Map<String, Value>,
    ) -> Result<(AuthPrincipal, Option<u64>), AuthError> {
        let invalid = |why: &str| Err(AuthError::InvalidToken(why.to_owned()));
        // "active" is the one required member; anything but `true` is not.
        if claims.get("active") != Some(&Value::Bool(true)) {
            return invalid("the token is not active");
        }
        let now = now();
        // A JWT NumericDate (RFC 7662 §2.2, RFC 7519 §2): seconds since the
        // epoch, which may be non-integer. A fraction counts toward the
        // token's expiring sooner (`exp` rounds down, `nbf` up); anything
        // else is refused, never read as "no expiry".
        let parse_time = |name: &str, round_up: bool| -> Result<Option<u64>, AuthError> {
            let malformed = || AuthError::InvalidToken(format!("malformed `{name}` claim"));
            match claims.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(value) if !round_up => crate::numeric_date_floor(value)
                    .map(Some)
                    .ok_or_else(malformed),
                Some(Value::Number(n)) => match n.as_u64() {
                    Some(seconds) => Ok(Some(seconds)),
                    None => {
                        let seconds = n.as_f64().filter(|s| s.is_finite() && *s >= 0.0);
                        let seconds = seconds.ok_or_else(malformed)?;
                        let whole = seconds.ceil();
                        // Past `u64::MAX` seconds is as good as never.
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        Ok(Some(whole.min(u64::MAX as f64) as u64))
                    }
                },
                Some(_) => Err(malformed()),
            }
        };
        let exp = parse_time("exp", false)?;
        if exp.is_some_and(|exp| exp.saturating_add(self.leeway) <= now) {
            return invalid("the token has expired");
        }
        if parse_time("nbf", true)?.is_some_and(|nbf| nbf > now.saturating_add(self.leeway)) {
            return invalid("the token is not yet valid");
        }
        let audiences: Vec<&str> = match claims.get("aud") {
            Some(Value::String(aud)) => vec![aud.as_str()],
            Some(Value::Array(auds)) => auds.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !audiences
            .iter()
            .any(|aud| self.audiences.iter().any(|ours| ours == aud))
        {
            return invalid("the token was not issued for this resource");
        }
        if !self.issuers.is_empty() {
            let iss = claims.get("iss").and_then(Value::as_str);
            if !iss.is_some_and(|iss| self.issuers.iter().any(|ours| ours == iss)) {
                return invalid("the token's issuer is not trusted");
            }
        }
        // `sub` is optional in an introspection answer (RFC 7662 §2.2). A
        // user's token without one still names its user as `username`, and
        // keying it by its `client_id` would make every user of that client
        // one principal. A client-credentials token names no user: its
        // client is who the caller is. The first of the three that is
        // present names the caller, so a later one never stands in for it;
        // and an empty one names nobody, since every token carrying it would
        // be one principal.
        // RFC 7662 §2.1: `token_type_hint` is only a hint; if the server
        // reports `token_type`, refuse non-Bearer (or non-string) values so
        // e.g. refresh tokens or malformed types cannot slip through.
        if let Some(token_type_val) = claims.get("token_type").filter(|v| !v.is_null()) {
            let Some(token_type) = token_type_val.as_str() else {
                return invalid("malformed `token_type` claim");
            };
            if !token_type.eq_ignore_ascii_case("bearer")
                && !token_type.eq_ignore_ascii_case("access_token")
            {
                return invalid("the token is not a Bearer access token");
            }
        }
        let subject = claims
            .get("sub")
            .filter(|v| !v.is_null())
            .or_else(|| claims.get("username").filter(|v| !v.is_null()))
            .or_else(|| claims.get("client_id").filter(|v| !v.is_null()))
            .and_then(Value::as_str)
            .filter(|subject| !subject.is_empty())
            .ok_or_else(|| AuthError::InvalidToken("the token names no subject".into()))?
            .to_owned();
        Ok((AuthPrincipal::new(subject, claims), exp))
    }
}

impl BearerValidator for IntrospectionValidator {
    fn validate<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<AuthPrincipal, AuthError>> {
        Box::pin(self.validate_inner(token))
    }

    fn audiences(&self) -> Vec<String> {
        self.audiences.clone()
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_sanitizes_endpoint_url() {
        let validator = IntrospectionValidator::new(
            "https://user:topsecret@auth.example.com/introspect?token=secret-query#frag",
            "https://mcp.example.com",
            ClientAuth::basic("rs", "basic-secret"),
        );
        let dbg = format!("{validator:?}");
        assert!(!dbg.contains("topsecret"), "{dbg}");
        assert!(!dbg.contains("secret-query"), "{dbg}");
        assert!(!dbg.contains("basic-secret"), "{dbg}");
        assert!(!dbg.contains("#frag"), "{dbg}");
        assert!(dbg.contains("https://auth.example.com/introspect"), "{dbg}");
    }
}
