//! Demonstrating Proof of Possession (DPoP, RFC 9449 / MCP SEP-1932).
//!
//! DPoP cryptographically binds OAuth 2.1 access tokens (and refresh tokens for
//! public clients) to an asymmetric proof key held by the client, preventing a
//! stolen token from being replayed by another party.
//!
//! - [`DpopKey`] wraps an in-process ECDSA (`ES256`, `ES384`) or Ed25519
//!   (`EdDSA`) key pair powered by `aws-lc-rs`, with PKCS#8 DER export/import
//!   for durable key storage and redacted `Debug`.
//! - [`DpopSigner`] abstracts proof signing so callers can plug in KMS, Vault
//!   Transit, OS keychain, or hardware-backed keys without private key bytes
//!   entering process memory.
//! - [`DpopNonceStore`] caches server-supplied `DPoP-Nonce` values per origin
//!   (RFC 9449 §8 and §9) with bounded memory and strict validation.
//! - [`sign_dpop_proof`] builds a fresh `dpop+jwt` proof with canonical `htu`,
//!   uppercase `htm`, unique `jti`, optional `ath`, and optional `nonce`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED_SIGNING, ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair,
    KeyPair as _,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::OAuthClientError;
use super::flow::Discovered;
use super::token_endpoint::random_urlsafe;

/// The RFC 9449 §4.2 explicit JWT media type for DPoP proofs (`dpop+jwt`).
pub const DPOP_JWT_TYP: &str = "dpop+jwt";

/// Maximum accepted length of a `DPoP-Nonce` header value.
const MAX_NONCE_LEN: usize = 4096;

/// Maximum distinct origins held in a [`DpopNonceStore`].
const MAX_NONCE_ORIGINS: usize = 64;

/// Maximum distinct issuers held in an engine's ephemeral key cache.
const MAX_EPHEMERAL_KEYS: usize = 64;

/// JWK parameters that carry private or symmetric key material and MUST NEVER
/// appear in a DPoP proof's embedded `jwk` header (RFC 9449 §4.2).
const FORBIDDEN_JWK_PARAMS: &[&str] = &["d", "p", "q", "dp", "dq", "qi", "oth", "k"];

/// Asymmetric JWS algorithms implemented natively by [`DpopKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DpopAlgorithm {
    /// ECDSA using P-256 and SHA-256 (recommended default).
    ES256,
    /// ECDSA using P-384 and SHA-384.
    ES384,
    /// Edwards-curve signatures (Ed25519).
    EdDSA,
}

impl DpopAlgorithm {
    /// Negotiation priority order: `ES256`, then `ES384`, then `EdDSA`.
    const PRIORITY: [Self; 3] = [Self::ES256, Self::ES384, Self::EdDSA];

    /// The JWS `alg` wire identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ES256 => "ES256",
            Self::ES384 => "ES384",
            Self::EdDSA => "EdDSA",
        }
    }

    /// Parse a wire `alg` identifier; `None` for `"none"`, symmetric, or
    /// unsupported algorithms.
    #[must_use]
    pub fn from_wire(alg: &str) -> Option<Self> {
        match alg {
            "ES256" => Some(Self::ES256),
            "ES384" => Some(Self::ES384),
            "EdDSA" => Some(Self::EdDSA),
            _ => None,
        }
    }

    /// Pick the highest-priority supported algorithm from an authorization
    /// server's `dpop_signing_alg_values_supported` list.
    #[must_use]
    pub fn negotiate(supported: &[String]) -> Option<Self> {
        Self::PRIORITY
            .into_iter()
            .find(|alg| supported.iter().any(|s| s == alg.as_str()))
    }

    /// Pick the highest-priority supported algorithm present in both
    /// `as_supported` and (when it lists at least one valid asymmetric
    /// algorithm) `rs_supported`.
    #[must_use]
    pub fn negotiate_with_constraints(
        as_supported: &[String],
        rs_supported: Option<&[String]>,
    ) -> Option<Self> {
        let Some(rs) = rs_supported else {
            return Self::negotiate(as_supported);
        };
        let rs_asymmetric: Vec<&str> = rs
            .iter()
            .map(String::as_str)
            .filter(|a| is_supported_asymmetric_alg(a))
            .collect();
        if rs_asymmetric.is_empty() {
            return Self::negotiate(as_supported);
        }
        Self::PRIORITY.into_iter().find(|alg| {
            let name = alg.as_str();
            as_supported.iter().any(|s| s == name) && rs_asymmetric.contains(&name)
        })
    }
}

impl core::fmt::Display for DpopAlgorithm {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `alg` is an RFC 9449 asymmetric JWS signing algorithm (rejects
/// `"none"`, symmetric `HS*`, and empty/unknown identifiers).
pub(crate) fn is_supported_asymmetric_alg(alg: &str) -> bool {
    matches!(
        alg,
        "ES256"
            | "ES384"
            | "ES512"
            | "RS256"
            | "RS384"
            | "RS512"
            | "PS256"
            | "PS384"
            | "PS512"
            | "EdDSA"
    )
}

/// Controls when an OAuth client engine uses DPoP (RFC 9449).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DpopMode {
    /// Automatically enable DPoP whenever the discovered authorization server
    /// advertises a compatible asymmetric algorithm in
    /// `dpop_signing_alg_values_supported` (default).
    #[default]
    Auto,
    /// Require DPoP: refuse authorization servers without a compatible
    /// asymmetric algorithm and refuse non-DPoP (`Bearer`) access tokens.
    Required,
    /// Never send DPoP proofs (still refuses resources whose metadata sets
    /// `dpop_bound_access_tokens_required: true`).
    Disabled,
}

/// Asymmetric signing hook for DPoP proofs (RFC 9449 §4.2).
///
/// Implement this trait to back DPoP with an external KMS, HSM, OS keychain,
/// or Vault Transit key without private key material entering process memory.
pub trait DpopSigner: Send + Sync {
    /// The JWS `alg` header value this signer produces (must be an asymmetric
    /// algorithm such as `"ES256"`, `"ES384"`, `"EdDSA"`, `"RS256"`, or
    /// `"PS256"`).
    fn algorithm(&self) -> &str;

    /// The public JWK (RFC 7517) embedded in the proof's `jwk` header. MUST
    /// NOT contain private or symmetric key parameters (`d`, `p`, `q`, `k`,
    /// etc.).
    fn public_jwk(&self) -> Value;

    /// The RFC 7638 SHA-256 JWK thumbprint (`jkt`) corresponding to
    /// [`public_jwk`](Self::public_jwk).
    fn thumbprint(&self) -> String;

    /// Sign the ASCII JWS signing input (`base64url(header).base64url(payload)`)
    /// and return the raw JWS signature bytes (fixed-width `r || s` for ECDSA,
    /// 64 bytes for Ed25519).
    fn sign_jws<'a>(
        &'a self,
        signing_input: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, OAuthClientError>>;
}

enum DpopKeyMaterial {
    Ecdsa(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

struct DpopKeyInner {
    algorithm: DpopAlgorithm,
    material: DpopKeyMaterial,
    public_jwk: Value,
    thumbprint: String,
}

/// An in-process asymmetric DPoP proof key pair (`ES256`, `ES384`, or
/// `EdDSA`). `Debug` never prints key material.
#[derive(Clone)]
pub struct DpopKey(Arc<DpopKeyInner>);

impl std::fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpopKey")
            .field("algorithm", &self.0.algorithm)
            .field("thumbprint", &self.0.thumbprint)
            .finish_non_exhaustive()
    }
}

impl DpopKey {
    /// Generate a fresh DPoP key pair using `algorithm`.
    ///
    /// # Errors
    /// [`OAuthClientError::TokenExchange`] if key generation or public JWK
    /// derivation fails.
    pub fn generate(algorithm: DpopAlgorithm) -> Result<Self, OAuthClientError> {
        let material = match algorithm {
            DpopAlgorithm::ES256 => {
                let kp =
                    EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).map_err(|_| {
                        OAuthClientError::TokenExchange("failed to generate ES256 DPoP key".into())
                    })?;
                DpopKeyMaterial::Ecdsa(kp)
            }
            DpopAlgorithm::ES384 => {
                let kp =
                    EcdsaKeyPair::generate(&ECDSA_P384_SHA384_FIXED_SIGNING).map_err(|_| {
                        OAuthClientError::TokenExchange("failed to generate ES384 DPoP key".into())
                    })?;
                DpopKeyMaterial::Ecdsa(kp)
            }
            DpopAlgorithm::EdDSA => {
                let kp = Ed25519KeyPair::generate().map_err(|_| {
                    OAuthClientError::TokenExchange("failed to generate EdDSA DPoP key".into())
                })?;
                DpopKeyMaterial::Ed25519(kp)
            }
        };
        Self::from_material(algorithm, material)
    }

    /// Generate a fresh `ES256` (P-256) DPoP key pair.
    ///
    /// # Errors
    /// [`OAuthClientError::TokenExchange`] if key generation fails.
    pub fn generate_es256() -> Result<Self, OAuthClientError> {
        Self::generate(DpopAlgorithm::ES256)
    }

    /// Load a DPoP key pair from PKCS#8 DER bytes (matching `algorithm`).
    ///
    /// # Errors
    /// [`OAuthClientError::TokenExchange`] if `der` does not decode as a valid
    /// private key for `algorithm`.
    pub fn from_pkcs8_der(algorithm: DpopAlgorithm, der: &[u8]) -> Result<Self, OAuthClientError> {
        let material = match algorithm {
            DpopAlgorithm::ES256 => {
                let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der).map_err(
                    |_| OAuthClientError::TokenExchange("invalid PKCS#8 DER for ES256 key".into()),
                )?;
                DpopKeyMaterial::Ecdsa(kp)
            }
            DpopAlgorithm::ES384 => {
                let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, der).map_err(
                    |_| OAuthClientError::TokenExchange("invalid PKCS#8 DER for ES384 key".into()),
                )?;
                DpopKeyMaterial::Ecdsa(kp)
            }
            DpopAlgorithm::EdDSA => {
                let kp = Ed25519KeyPair::from_pkcs8(der).map_err(|_| {
                    OAuthClientError::TokenExchange("invalid PKCS#8 DER for EdDSA key".into())
                })?;
                DpopKeyMaterial::Ed25519(kp)
            }
        };
        Self::from_material(algorithm, material)
    }

    /// Export this key pair as PKCS#8 DER bytes wrapped in [`Zeroizing`] so
    /// callers can persist the proof key across restarts alongside a durable
    /// credential store.
    ///
    /// # Errors
    /// [`OAuthClientError::TokenExchange`] if serialization fails.
    pub fn to_pkcs8_der(&self) -> Result<Zeroizing<Vec<u8>>, OAuthClientError> {
        let doc = match &self.0.material {
            DpopKeyMaterial::Ecdsa(kp) => kp.to_pkcs8v1(),
            DpopKeyMaterial::Ed25519(kp) => kp.to_pkcs8(),
        }
        .map_err(|_| OAuthClientError::TokenExchange("failed to export DPoP key".into()))?;
        Ok(Zeroizing::new(doc.as_ref().to_vec()))
    }

    /// The algorithm this key pair signs with.
    #[must_use]
    pub fn algorithm(&self) -> DpopAlgorithm {
        self.0.algorithm
    }

    /// The public JWK embedded in generated DPoP proofs.
    #[must_use]
    pub fn public_jwk(&self) -> &Value {
        &self.0.public_jwk
    }

    /// The RFC 7638 SHA-256 JWK thumbprint (`jkt`) of this key pair.
    #[must_use]
    pub fn thumbprint(&self) -> &str {
        &self.0.thumbprint
    }

    fn from_material(
        algorithm: DpopAlgorithm,
        material: DpopKeyMaterial,
    ) -> Result<Self, OAuthClientError> {
        let public_jwk = match (algorithm, &material) {
            (DpopAlgorithm::ES256, DpopKeyMaterial::Ecdsa(kp)) => {
                let bytes = kp.public_key().as_ref();
                if bytes.len() != 65 || bytes[0] != 0x04 {
                    return Err(OAuthClientError::TokenExchange(
                        "unexpected uncompressed P-256 public key encoding".into(),
                    ));
                }
                json!({
                    "kty": "EC",
                    "crv": "P-256",
                    "x": URL_SAFE_NO_PAD.encode(&bytes[1..33]),
                    "y": URL_SAFE_NO_PAD.encode(&bytes[33..65]),
                })
            }
            (DpopAlgorithm::ES384, DpopKeyMaterial::Ecdsa(kp)) => {
                let bytes = kp.public_key().as_ref();
                if bytes.len() != 97 || bytes[0] != 0x04 {
                    return Err(OAuthClientError::TokenExchange(
                        "unexpected uncompressed P-384 public key encoding".into(),
                    ));
                }
                json!({
                    "kty": "EC",
                    "crv": "P-384",
                    "x": URL_SAFE_NO_PAD.encode(&bytes[1..49]),
                    "y": URL_SAFE_NO_PAD.encode(&bytes[49..97]),
                })
            }
            (DpopAlgorithm::EdDSA, DpopKeyMaterial::Ed25519(kp)) => {
                let bytes = kp.public_key().as_ref();
                if bytes.len() != 32 {
                    return Err(OAuthClientError::TokenExchange(
                        "unexpected Ed25519 public key encoding".into(),
                    ));
                }
                json!({
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "x": URL_SAFE_NO_PAD.encode(bytes),
                })
            }
            _ => {
                return Err(OAuthClientError::TokenExchange(
                    "DPoP key material does not match algorithm".into(),
                ));
            }
        };
        let thumbprint = jwk_thumbprint(&public_jwk)?;
        Ok(Self(Arc::new(DpopKeyInner {
            algorithm,
            material,
            public_jwk,
            thumbprint,
        })))
    }
}

impl DpopSigner for DpopKey {
    fn algorithm(&self) -> &str {
        self.0.algorithm.as_str()
    }

    fn public_jwk(&self) -> Value {
        self.0.public_jwk.clone()
    }

    fn thumbprint(&self) -> String {
        self.0.thumbprint.clone()
    }

    fn sign_jws<'a>(
        &'a self,
        signing_input: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, OAuthClientError>> {
        let result = match &self.0.material {
            DpopKeyMaterial::Ecdsa(kp) => kp
                .sign(&SystemRandom::new(), signing_input)
                .map(|sig| sig.as_ref().to_vec())
                .map_err(|_| {
                    OAuthClientError::TokenExchange("failed to sign DPoP proof (ECDSA)".into())
                }),
            DpopKeyMaterial::Ed25519(kp) => kp
                .try_sign(signing_input)
                .map(|sig| sig.as_ref().to_vec())
                .map_err(|_| {
                    OAuthClientError::TokenExchange("failed to sign DPoP proof (EdDSA)".into())
                }),
        };
        Box::pin(std::future::ready(result))
    }
}

/// Compute the RFC 7638 §3 SHA-256 JWK thumbprint (`base64url(SHA-256(canonical))`)
/// for an `"EC"`, `"OKP"`, or `"RSA"` public JWK.
///
/// # Errors
/// [`OAuthClientError::TokenExchange`] if `jwk` is not an object, uses an
/// unsupported `kty`, or omits a required string member.
pub fn jwk_thumbprint(jwk: &Value) -> Result<String, OAuthClientError> {
    let obj = jwk
        .as_object()
        .ok_or_else(|| OAuthClientError::TokenExchange("JWK must be a JSON object".into()))?;
    let required = |name: &str| -> Result<&str, OAuthClientError> {
        obj.get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                OAuthClientError::TokenExchange(format!("JWK missing required member `{name}`"))
            })
    };
    let kty = required("kty")?;
    let mut canonical = BTreeMap::<&str, &str>::new();
    match kty {
        "EC" => {
            canonical.insert("crv", required("crv")?);
            canonical.insert("kty", kty);
            canonical.insert("x", required("x")?);
            canonical.insert("y", required("y")?);
        }
        "OKP" => {
            canonical.insert("crv", required("crv")?);
            canonical.insert("kty", kty);
            canonical.insert("x", required("x")?);
        }
        "RSA" => {
            canonical.insert("e", required("e")?);
            canonical.insert("kty", kty);
            canonical.insert("n", required("n")?);
        }
        other => {
            return Err(OAuthClientError::TokenExchange(format!(
                "unsupported JWK key type `{other}` for thumbprint"
            )));
        }
    }
    let json = serde_json::to_vec(&canonical)
        .map_err(|e| OAuthClientError::TokenExchange(format!("failed to canonicalize JWK: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(&json)))
}

/// Canonicalize an HTTP(S) target URL into an RFC 9449 §4.2 `htu` value by
/// removing any query, fragment, and userinfo components.
///
/// # Errors
/// [`OAuthClientError::TokenExchange`] if `raw_url` is invalid or does not use
/// `http` or `https` with a host.
pub fn canonical_htu(raw_url: &str) -> Result<String, OAuthClientError> {
    let mut parsed = url::Url::parse(raw_url)
        .map_err(|_| OAuthClientError::TokenExchange("invalid target URL for DPoP htu".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err(OAuthClientError::TokenExchange(
            "DPoP htu must be an http or https URL with a host".into(),
        ));
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.into())
}

/// Compute the RFC 9449 §4.2 `ath` claim: `base64url(SHA-256(access_token))`.
#[must_use]
pub fn access_token_hash(access_token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(access_token.as_bytes()))
}

/// Validate a `DPoP-Nonce` header value: non-empty, bounded to
/// [`MAX_NONCE_LEN`] bytes, printable ASCII only (no control chars, CR/LF,
/// NUL, or non-ASCII).
#[must_use]
pub fn validate_dpop_nonce(nonce: &str) -> bool {
    let trimmed = nonce.trim_matches([' ', '\t']);
    !trimmed.is_empty()
        && trimmed.len() <= MAX_NONCE_LEN
        && trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Build and sign a fresh RFC 9449 `dpop+jwt` proof for `method` and `url`.
///
/// When `access_token` is supplied, the `ath` claim binds the proof to that
/// token. When `nonce` is supplied, it is validated and included as the `nonce`
/// claim.
///
/// # Errors
/// [`OAuthClientError::TokenExchange`] if the signer declares a non-asymmetric
/// algorithm, includes private/symmetric JWK parameters, supplies an invalid
/// URL or nonce, or fails to sign.
pub async fn sign_dpop_proof(
    signer: &dyn DpopSigner,
    method: &str,
    url: &str,
    access_token: Option<&str>,
    nonce: Option<&str>,
) -> Result<Zeroizing<String>, OAuthClientError> {
    let alg = signer.algorithm();
    if !is_supported_asymmetric_alg(alg) {
        return Err(OAuthClientError::TokenExchange(format!(
            "DPoP signer algorithm `{alg}` is not a supported asymmetric JWS algorithm"
        )));
    }
    let public_jwk = signer.public_jwk();
    let obj = public_jwk.as_object().ok_or_else(|| {
        OAuthClientError::TokenExchange("DPoP signer public_jwk must be a JSON object".into())
    })?;
    if let Some(forbidden) = FORBIDDEN_JWK_PARAMS.iter().find(|p| obj.contains_key(**p)) {
        return Err(OAuthClientError::TokenExchange(format!(
            "DPoP signer public_jwk must not contain private/symmetric parameter `{forbidden}`"
        )));
    }
    let htu = canonical_htu(url)?;
    let jti = random_urlsafe(24)?;
    let iat = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let header = json!({
        "typ": DPOP_JWT_TYP,
        "alg": alg,
        "jwk": public_jwk,
    });
    let mut payload = serde_json::Map::new();
    payload.insert("jti".to_owned(), Value::String(jti));
    payload.insert("htm".to_owned(), Value::String(method.to_ascii_uppercase()));
    payload.insert("htu".to_owned(), Value::String(htu));
    payload.insert("iat".to_owned(), Value::from(iat));
    if let Some(token) = access_token {
        payload.insert("ath".to_owned(), Value::String(access_token_hash(token)));
    }
    if let Some(raw_nonce) = nonce {
        let trimmed = raw_nonce.trim_matches([' ', '\t']);
        if !validate_dpop_nonce(trimmed) {
            return Err(OAuthClientError::TokenExchange(
                "invalid DPoP nonce value".into(),
            ));
        }
        payload.insert("nonce".to_owned(), Value::String(trimmed.to_owned()));
    }

    let header_bytes = serde_json::to_vec(&header).map_err(|e| {
        OAuthClientError::TokenExchange(format!("failed to encode DPoP header: {e}"))
    })?;
    let payload_bytes = serde_json::to_vec(&Value::Object(payload)).map_err(|e| {
        OAuthClientError::TokenExchange(format!("failed to encode DPoP payload: {e}"))
    })?;
    let mut signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_bytes),
        URL_SAFE_NO_PAD.encode(payload_bytes),
    );
    let signature = signer.sign_jws(signing_input.as_bytes()).await?;
    if signature.is_empty() {
        return Err(OAuthClientError::TokenExchange(
            "DPoP signer returned an empty signature".into(),
        ));
    }
    signing_input.push('.');
    signing_input.push_str(&URL_SAFE_NO_PAD.encode(signature));
    Ok(Zeroizing::new(signing_input))
}

/// Thread-safe, origin-keyed cache of server-supplied `DPoP-Nonce` values
/// (RFC 9449 §8 and §9), bounded to [`MAX_NONCE_ORIGINS`] distinct origins.
/// `Debug` prints only the entry count, never nonce values.
#[derive(Clone, Default)]
pub struct DpopNonceStore {
    inner: Arc<Mutex<BTreeMap<String, String>>>,
}

impl std::fmt::Debug for DpopNonceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpopNonceStore")
            .field("origins", &self.inner.lock().len())
            .finish()
    }
}

impl DpopNonceStore {
    /// Create an empty nonce store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return the cached nonce for `url`'s origin, if any.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<String> {
        let key = origin_key(url)?;
        self.inner.lock().get(&key).cloned()
    }

    /// Validate and store `nonce` for `url`'s origin. Returns `false` (leaving
    /// the cache unchanged) if `url` has no HTTP(S) origin or `nonce` fails
    /// [`validate_dpop_nonce`].
    pub fn set(&self, url: &str, nonce: &str) -> bool {
        let trimmed = nonce.trim_matches([' ', '\t']);
        if !validate_dpop_nonce(trimmed) {
            return false;
        }
        let Some(key) = origin_key(url) else {
            return false;
        };
        let mut map = self.inner.lock();
        if !map.contains_key(&key) && map.len() >= MAX_NONCE_ORIGINS {
            map.pop_first();
        }
        map.insert(key, trimmed.to_owned());
        true
    }

    /// Clear any cached nonce for `url`'s origin.
    pub fn clear(&self, url: &str) {
        if let Some(key) = origin_key(url) {
            self.inner.lock().remove(&key);
        }
    }
}

fn origin_key(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    (origin != "null").then_some(origin)
}

/// Shared DPoP configuration and per-issuer ephemeral key / nonce caches held
/// by each OAuth client engine.
#[derive(Clone, Default)]
pub(crate) struct DpopClientState {
    mode: DpopMode,
    signer: Option<Arc<dyn DpopSigner>>,
    ephemeral_keys: Arc<Mutex<BTreeMap<String, Arc<dyn DpopSigner>>>>,
    nonces: DpopNonceStore,
}

impl DpopClientState {
    pub(crate) fn with_mode(mut self, mode: DpopMode) -> Self {
        self.mode = mode;
        self
    }

    pub(crate) fn with_signer(mut self, signer: Arc<dyn DpopSigner>) -> Self {
        self.signer = Some(signer);
        self
    }

    pub(crate) fn is_required(&self, discovered: &Discovered) -> bool {
        self.mode == DpopMode::Required
            || discovered.resource.dpop_bound_access_tokens_required == Some(true)
    }

    pub(crate) fn nonces(&self) -> &DpopNonceStore {
        &self.nonces
    }

    pub(crate) fn resolve_signer(
        &self,
        discovered: &Discovered,
    ) -> Result<Option<Arc<dyn DpopSigner>>, OAuthClientError> {
        let rs_required = discovered.resource.dpop_bound_access_tokens_required == Some(true);
        if self.mode == DpopMode::Disabled {
            if rs_required {
                return Err(OAuthClientError::Discovery(
                    "protected resource requires DPoP-bound tokens, but DPoP is disabled".into(),
                ));
            }
            return Ok(None);
        }

        let required = self.mode == DpopMode::Required || rs_required;
        let as_algs: Vec<String> = discovered
            .server
            .dpop_signing_alg_values_supported
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|a| is_supported_asymmetric_alg(a))
            .cloned()
            .collect();

        if as_algs.is_empty() {
            if required {
                return Err(OAuthClientError::Discovery(format!(
                    "authorization server {} does not advertise any asymmetric DPoP signing algorithm",
                    discovered.server.issuer
                )));
            }
            return Ok(None);
        }

        if let Some(signer) = &self.signer {
            let alg = signer.algorithm();
            if !is_supported_asymmetric_alg(alg) {
                return Err(OAuthClientError::TokenExchange(format!(
                    "configured DPoP signer algorithm `{alg}` is not asymmetric"
                )));
            }
            if !as_algs.iter().any(|a| a == alg) {
                return Err(OAuthClientError::Discovery(format!(
                    "authorization server {} does not support configured DPoP algorithm `{alg}`",
                    discovered.server.issuer
                )));
            }
            if let Some(rs_supported) = discovered
                .resource
                .dpop_signing_alg_values_supported
                .as_deref()
            {
                let rs_asym: Vec<&str> = rs_supported
                    .iter()
                    .map(String::as_str)
                    .filter(|a| is_supported_asymmetric_alg(a))
                    .collect();
                if !rs_asym.is_empty() && !rs_asym.contains(&alg) {
                    return Err(OAuthClientError::Discovery(format!(
                        "protected resource does not support configured DPoP algorithm `{alg}`"
                    )));
                }
            }
            return Ok(Some(Arc::clone(signer)));
        }

        let Some(alg) = DpopAlgorithm::negotiate_with_constraints(
            &as_algs,
            discovered
                .resource
                .dpop_signing_alg_values_supported
                .as_deref(),
        ) else {
            if required {
                return Err(OAuthClientError::Discovery(format!(
                    "no mutually supported DPoP signing algorithm for {}",
                    discovered.server.issuer
                )));
            }
            return Ok(None);
        };

        let mut keys = self.ephemeral_keys.lock();
        if let Some(existing) = keys.get(&discovered.server.issuer)
            && existing.algorithm() == alg.as_str()
        {
            return Ok(Some(Arc::clone(existing)));
        }
        let generated: Arc<dyn DpopSigner> = Arc::new(DpopKey::generate(alg)?);
        if !keys.contains_key(&discovered.server.issuer) && keys.len() >= MAX_EPHEMERAL_KEYS {
            keys.pop_first();
        }
        keys.insert(discovered.server.issuer.clone(), Arc::clone(&generated));
        Ok(Some(generated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{
        ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, ED25519, UnparsedPublicKey,
    };

    #[test]
    fn rfc_7638_rsa_thumbprint_vector() {
        // Exact test vector from RFC 7638 §3.1.
        let jwk = json!({
            "kty": "RSA",
            "n": "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM78LhWx4cbbfAAtVT86zwu1RK7aPFFxuhDR1L6tSoc_BJECPebWKRXjBZCiFV4n3oknjhMstn64tZ_2W-5JsGY4Hc5n9yBXArwl93lqt7_RN5w6Cf0h4QyQ5v-65YGjQR0_FDW2QvzqY368QQMicAtaSqzs8KJZgnYb9c7d0zgdAZHzu6qMQvRL5hajrn1n91CbOpbISD08qNLyrdkt-bFTWhAI4vMQFh6WeZu0fM4lFd2NcRwr3XPksINHaQ-G_xBniIqbw0Ls1jF44-csFCur-kEgU8awapJzKnqDKgw",
            "e": "AQAB",
            "alg": "RS256",
            "kid": "2011-04-29"
        });
        assert_eq!(
            jwk_thumbprint(&jwk).unwrap(),
            "NzbLsXh8uDCcd-6MNwXF4W_7noWXFZAfHkxZsRGC9Xs"
        );
    }

    #[tokio::test]
    async fn generated_keys_round_trip_and_verify_proofs() {
        for (alg, verifier) in [
            (
                DpopAlgorithm::ES256,
                &ECDSA_P256_SHA256_FIXED as &dyn aws_lc_rs::signature::VerificationAlgorithm,
            ),
            (DpopAlgorithm::ES384, &ECDSA_P384_SHA384_FIXED),
            (DpopAlgorithm::EdDSA, &ED25519),
        ] {
            let key = DpopKey::generate(alg).unwrap();
            let dbg = format!("{key:?}");
            assert!(dbg.contains(alg.as_str()));
            assert!(dbg.contains(key.thumbprint()));

            let jwk = key.public_jwk();
            for forbidden in FORBIDDEN_JWK_PARAMS {
                assert!(
                    jwk.get(*forbidden).is_none(),
                    "{alg} public JWK exposed {forbidden}"
                );
            }
            assert_eq!(jwk_thumbprint(jwk).unwrap(), key.thumbprint());

            let pkcs8 = key.to_pkcs8_der().unwrap();
            let reloaded = DpopKey::from_pkcs8_der(alg, &pkcs8).unwrap();
            assert_eq!(reloaded.public_jwk(), key.public_jwk());
            assert_eq!(reloaded.thumbprint(), key.thumbprint());

            let proof1 = sign_dpop_proof(
                &reloaded,
                "post",
                "https://mcp.example/mcp?ignored=1#frag",
                Some("tok-123"),
                Some("nonce-abc"),
            )
            .await
            .unwrap();
            let proof2 = sign_dpop_proof(&reloaded, "post", "https://mcp.example/mcp", None, None)
                .await
                .unwrap();

            let parts: Vec<&str> = proof1.split('.').collect();
            assert_eq!(parts.len(), 3);
            let header: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
            let claims: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
            let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
            assert_eq!(header["typ"], DPOP_JWT_TYP);
            assert_eq!(header["alg"], alg.as_str());
            assert_eq!(header["jwk"], *jwk);
            assert_eq!(claims["htm"], "POST");
            assert_eq!(claims["htu"], "https://mcp.example/mcp");
            assert_eq!(claims["ath"], access_token_hash("tok-123"));
            assert_eq!(claims["nonce"], "nonce-abc");

            let parts2: Vec<&str> = proof2.split('.').collect();
            let claims2: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts2[1]).unwrap()).unwrap();
            assert_ne!(claims["jti"], claims2["jti"]);
            assert!(claims2.get("ath").is_none());
            assert!(claims2.get("nonce").is_none());

            // Verify cryptographic signature using the embedded public JWK.
            let mut pub_bytes = Vec::new();
            match alg {
                DpopAlgorithm::ES256 | DpopAlgorithm::ES384 => {
                    pub_bytes.push(0x04);
                    pub_bytes.extend(URL_SAFE_NO_PAD.decode(jwk["x"].as_str().unwrap()).unwrap());
                    pub_bytes.extend(URL_SAFE_NO_PAD.decode(jwk["y"].as_str().unwrap()).unwrap());
                }
                DpopAlgorithm::EdDSA => {
                    pub_bytes.extend(URL_SAFE_NO_PAD.decode(jwk["x"].as_str().unwrap()).unwrap());
                }
            }
            let signed = format!("{}.{}", parts[0], parts[1]);
            UnparsedPublicKey::new(verifier, pub_bytes)
                .verify(signed.as_bytes(), &sig)
                .expect("DPoP proof signature must verify");
        }
    }

    #[test]
    fn canonical_htu_and_ath() {
        assert_eq!(
            canonical_htu("https://user:pw@example.com:443/mcp?a=1#frag").unwrap(),
            "https://example.com/mcp"
        );
        assert_eq!(
            canonical_htu("http://127.0.0.1:8080/token?x=2").unwrap(),
            "http://127.0.0.1:8080/token"
        );
        for bad in ["javascript:alert(1)", "ws://example.com/ws", "not a url"] {
            assert!(canonical_htu(bad).is_err(), "{bad}");
        }
        // Known SHA-256 base64url digest of ASCII "abc".
        assert_eq!(
            access_token_hash("abc"),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
    }

    #[tokio::test]
    async fn sign_dpop_proof_rejects_bad_alg_and_private_jwk() {
        struct BadSigner {
            alg: &'static str,
            jwk: Value,
        }
        impl DpopSigner for BadSigner {
            fn algorithm(&self) -> &str {
                self.alg
            }
            fn public_jwk(&self) -> Value {
                self.jwk.clone()
            }
            fn thumbprint(&self) -> String {
                "unused".into()
            }
            fn sign_jws<'a>(
                &'a self,
                _: &'a [u8],
            ) -> BoxFuture<'a, Result<Vec<u8>, OAuthClientError>> {
                Box::pin(std::future::ready(Ok(vec![1, 2, 3])))
            }
        }
        let public = json!({"kty":"EC","crv":"P-256","x":"AA","y":"BB"});
        for alg in ["none", "HS256", ""] {
            let s = BadSigner {
                alg,
                jwk: public.clone(),
            };
            assert!(
                sign_dpop_proof(&s, "POST", "https://mcp.example/mcp", None, None)
                    .await
                    .is_err(),
                "alg {alg:?} must be refused"
            );
        }
        let private = json!({"kty":"EC","crv":"P-256","x":"AA","y":"BB","d":"secret"});
        let s = BadSigner {
            alg: "ES256",
            jwk: private,
        };
        assert!(
            sign_dpop_proof(&s, "POST", "https://mcp.example/mcp", None, None)
                .await
                .is_err()
        );
    }

    #[test]
    fn algorithm_negotiation_and_nonce_store() {
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            DpopAlgorithm::negotiate(&s(&["none", "HS256", "EdDSA", "ES384", "ES256"])),
            Some(DpopAlgorithm::ES256)
        );
        assert_eq!(
            DpopAlgorithm::negotiate(&s(&["none", "HS256", "RS256"])),
            None
        );
        assert_eq!(
            DpopAlgorithm::negotiate_with_constraints(
                &s(&["ES256", "EdDSA"]),
                Some(&s(&["EdDSA"]))
            ),
            Some(DpopAlgorithm::EdDSA)
        );
        assert_eq!(
            DpopAlgorithm::negotiate_with_constraints(&s(&["ES256"]), Some(&s(&["EdDSA"]))),
            None
        );
        assert_eq!(
            DpopAlgorithm::negotiate_with_constraints(&s(&["ES256"]), Some(&s(&[]))),
            Some(DpopAlgorithm::ES256)
        );

        let store = DpopNonceStore::new();
        assert!(store.set("https://mcp.example/mcp", "secret-nonce-1"));
        assert_eq!(
            store.get("https://mcp.example/other"),
            Some("secret-nonce-1".into())
        );
        assert_eq!(store.get("https://other.example/mcp"), None);
        assert!(!format!("{store:?}").contains("secret-nonce-1"));

        for bad in ["", "   ", "bad\r\nheader", "bad\0nul"] {
            assert!(!store.set("https://mcp.example/mcp", bad), "{bad:?}");
        }
        assert!(!store.set("https://mcp.example/mcp", &"a".repeat(MAX_NONCE_LEN + 1)));
        assert!(!store.set("ws://mcp.example/ws", "valid-nonce"));

        for i in 0..=MAX_NONCE_ORIGINS {
            assert!(store.set(&format!("https://s{i}.example/mcp"), "n"));
        }
        assert_eq!(store.inner.lock().len(), MAX_NONCE_ORIGINS);
        store.clear("https://mcp.example/mcp");
        assert_eq!(store.get("https://mcp.example/mcp"), None);
    }
}
