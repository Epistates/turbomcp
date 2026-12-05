use super::*;

// ---- request-state sealing -----------------------------------------------------

/// The token format's version prefix.
const STATE_VERSION: &str = "v2";
/// Bytes of key id at the front of a sealed state.
const KID_LEN: usize = 4;
/// XChaCha20's nonce length: long enough to draw at random for every state.
const NONCE_LEN: usize = 24;

/// One key a sealer can open states with.
#[derive(Clone)]
struct StateKey {
    /// The first bytes of a hash of the key, so a token names the key that
    /// sealed it without revealing it.
    kid: [u8; KID_LEN],
    cipher: XChaCha20Poly1305,
}

impl StateKey {
    fn new(mut key: [u8; 32]) -> Self {
        use sha2::{Digest as _, Sha256};
        use zeroize::Zeroize as _;
        let digest = Sha256::new()
            .chain_update(b"turbomcp requestState key id")
            .chain_update(key)
            .finalize();
        let mut kid = [0u8; KID_LEN];
        kid.copy_from_slice(&digest[..KID_LEN]);
        let cipher = XChaCha20Poly1305::new(&key.into());
        key.zeroize();
        Self { kid, cipher }
    }

    /// What the AEAD binds besides the plaintext: the format and the key.
    fn associated_data(&self) -> [u8; 2 + KID_LEN] {
        let mut aad = [0u8; 2 + KID_LEN];
        aad[..2].copy_from_slice(STATE_VERSION.as_bytes());
        aad[2..].copy_from_slice(&self.kid);
        aad
    }
}

/// Ephemeral per-process key vs explicitly configured rotating key ring.
#[derive(Clone)]
enum KeyRing {
    Ephemeral(StateKey),
    Configured(Arc<[StateKey]>),
}

impl KeyRing {
    fn primary(&self) -> &StateKey {
        match self {
            Self::Ephemeral(key) => key,
            Self::Configured(keys) => &keys[0],
        }
    }

    fn all(&self) -> &[StateKey] {
        match self {
            Self::Ephemeral(key) => core::slice::from_ref(key),
            Self::Configured(keys) => keys,
        }
    }
}

/// Maximum number of redeemed `jti` nonces tracked for replay protection.
const MAX_REPLAY_ENTRIES: u64 = 65_536;

/// Seals and opens `requestState` blobs with XChaCha20-Poly1305.
///
/// A state round-trips through the client, so it is both attacker-controlled
/// input and something the client can read. Sealing it with an AEAD keeps
/// what a handler stored (and the principal it is bound to) confidential, and
/// rejects anything altered. The token is `v2.` followed by base64url of
/// `key id ‖ nonce ‖ ciphertext`.
///
/// The key defaults to a per-dispatcher random secret, which is right for a
/// single process: nothing else can mint a state it will accept, and a restart
/// invalidates every outstanding one. A deployment running more than one
/// replica supplies shared keys instead, and rotates them without breaking
/// states in flight: see
/// [`ServerBuilder::with_state_keys`](crate::ServerBuilder::with_state_keys).
#[derive(Clone)]
pub(crate) struct StateSealer {
    /// The key states are sealed with first, then the ones still accepted.
    keys: KeyRing,
    limit: usize,
    ttl: Duration,
    /// Bounded cache of redeemed token ids (`jti`) to prevent replay within the
    /// token's TTL window.
    redeemed: moka::sync::Cache<[u8; 16], ()>,
}

fn build_replay_cache(ttl: Duration) -> moka::sync::Cache<[u8; 16], ()> {
    moka::sync::Cache::builder()
        .max_capacity(MAX_REPLAY_ENTRIES)
        .time_to_live(ttl.max(Duration::from_secs(1)))
        .build()
}

impl StateSealer {
    pub(crate) fn new() -> Self {
        let mut key = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *key).expect("the OS random source is unavailable");
        Self {
            keys: KeyRing::Ephemeral(StateKey::new(*key)),
            limit: DEFAULT_STATE_BYTES,
            ttl: DEFAULT_STATE_TTL,
            redeemed: build_replay_cache(DEFAULT_STATE_TTL),
        }
    }

    /// A sealer that seals with `current` and also opens states sealed with
    /// any of `previous` (keys being rotated out).
    pub(crate) fn from_keys(
        current: [u8; 32],
        previous: impl IntoIterator<Item = [u8; 32]>,
    ) -> Self {
        let keys: Vec<StateKey> = std::iter::once(current)
            .chain(previous)
            .map(StateKey::new)
            .collect();
        Self {
            keys: KeyRing::Configured(keys.into()),
            limit: DEFAULT_STATE_BYTES,
            ttl: DEFAULT_STATE_TTL,
            redeemed: build_replay_cache(DEFAULT_STATE_TTL),
        }
    }

    /// The same sealer with a different payload cap.
    pub(crate) fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.max(1024);
        self
    }

    /// The same sealer with a different redemption window.
    pub(crate) fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self.redeemed = build_replay_cache(ttl);
        self
    }

    /// Seal handler `data` into the opaque wire string. The sealed payload
    /// binds the originating `method` (a request binding), the authenticated
    /// `subject` (a state minted for one principal can't be replayed by
    /// another; `None` for an unauthenticated request), a single-use `jti`,
    /// and an expiry.
    pub(crate) fn seal(
        &self,
        method: &str,
        subject: Option<&str>,
        data: &Value,
    ) -> McpResult<String> {
        let expires_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .saturating_add(self.ttl.as_millis());
        let expires_ms = u64::try_from(expires_ms).unwrap_or(u64::MAX);
        let mut jti = [0u8; 16];
        getrandom::fill(&mut jti)
            .map_err(|_| McpError::internal("the OS random source is unavailable"))?;
        let payload = serde_json::to_vec(&json!({
            "m": method,
            "sub": subject,
            "exp_ms": expires_ms,
            "jti": URL_SAFE_NO_PAD.encode(jti),
            "d": data
        }))
        .map_err(|e| McpError::internal(format!("serialize request state: {e}")))?;
        // The server's own configuration, not anything the client sent: an
        // `invalid_params` here told the client to fix a request it cannot
        // change, and every retry failed the same way.
        if payload.len() > self.limit {
            return Err(McpError::internal(format!(
                "request state is {} bytes, over this server's {}-byte limit; raise it with \
                 `ServerBuilder::with_request_state_limit`",
                payload.len(),
                self.limit
            )));
        }
        self.seal_bytes(&payload)
    }

    pub(super) fn seal_bytes(&self, payload: &[u8]) -> McpResult<String> {
        let key = self.keys.primary();
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce)
            .map_err(|_| McpError::internal("the OS random source is unavailable"))?;
        let sealed = key
            .cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: payload,
                    aad: &key.associated_data(),
                },
            )
            .map_err(|_| McpError::internal("could not seal request state"))?;
        let mut token = Vec::with_capacity(KID_LEN + NONCE_LEN + sealed.len());
        token.extend_from_slice(&key.kid);
        token.extend_from_slice(&nonce);
        token.extend_from_slice(&sealed);
        Ok(format!("{STATE_VERSION}.{}", URL_SAFE_NO_PAD.encode(token)))
    }

    /// Open an inbound `requestState` and return the embedded handler data.
    ///
    /// The error is deliberately uniform: a forger learns nothing about
    /// *which* check failed.
    pub(crate) fn open(
        &self,
        method: &str,
        subject: Option<&str>,
        token: &str,
    ) -> McpResult<Value> {
        fn rejected() -> McpError {
            McpError::invalid_params("requestState failed verification")
        }
        // Bound work before touching anything attacker-sized.
        if token.len() > 2 * self.limit {
            return Err(rejected());
        }
        let encoded = token
            .strip_prefix(STATE_VERSION)
            .and_then(|rest| rest.strip_prefix('.'))
            .ok_or_else(rejected)?;
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| rejected())?;
        if bytes.len() < KID_LEN + NONCE_LEN {
            return Err(rejected());
        }
        let (kid, rest) = bytes.split_at(KID_LEN);
        let (nonce, sealed) = rest.split_at(NONCE_LEN);
        let nonce = XNonce::try_from(nonce).map_err(|_| rejected())?;
        let payload = self
            .keys
            .all()
            .iter()
            .filter(|key| key.kid == kid)
            .find_map(|key| {
                key.cipher
                    .decrypt(
                        &nonce,
                        Payload {
                            msg: sealed,
                            aad: &key.associated_data(),
                        },
                    )
                    .ok()
            })
            .ok_or_else(rejected)?;
        let parsed: Value = serde_json::from_slice(&payload).map_err(|_| rejected())?;
        if parsed.get("m").and_then(Value::as_str) != Some(method) {
            return Err(rejected());
        }
        // Principal binding: the redeeming subject must match the minting one
        // (both `None` for unauthenticated requests).
        if parsed.get("sub").and_then(Value::as_str) != subject {
            return Err(rejected());
        }
        let now_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let expired = if let Some(exp_ms) = parsed.get("exp_ms").and_then(Value::as_u64) {
            exp_ms <= now_ms
        } else {
            let now_secs = now_ms / 1000;
            parsed.get("exp").and_then(Value::as_u64).unwrap_or(0) <= now_secs
        };
        if expired {
            return Err(rejected());
        }
        if let Some(jti_str) = parsed.get("jti").and_then(Value::as_str) {
            let decoded = URL_SAFE_NO_PAD.decode(jti_str).map_err(|_| rejected())?;
            let jti: [u8; 16] = decoded.try_into().map_err(|_| rejected())?;
            let already_used = self.redeemed.get(&jti).is_some();
            if already_used {
                return Err(rejected());
            }
            self.redeemed.insert(jti, ());
        }
        Ok(parsed.get("d").cloned().unwrap_or(Value::Null))
    }
}
