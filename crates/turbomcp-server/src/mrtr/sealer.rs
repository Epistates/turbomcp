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
}

/// An opened `requestState`: the handler's data, and what a
/// [`RequestStateRedeemer`](crate::RequestStateRedeemer) needs to admit it
/// once.
pub(crate) struct OpenedState {
    pub(crate) data: Value,
    /// The id the state was sealed with (`jti`); `None` for a state sealed
    /// before states carried one.
    pub(crate) id: Option<String>,
    /// When the state stops being accepted.
    pub(crate) expires: SystemTime,
}

impl StateSealer {
    pub(crate) fn new() -> Self {
        let mut key = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *key).expect("the OS random source is unavailable");
        Self {
            keys: KeyRing::Ephemeral(StateKey::new(*key)),
            limit: DEFAULT_STATE_BYTES,
            ttl: DEFAULT_STATE_TTL,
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
        self
    }

    /// Seal handler `data` into the opaque wire string. The sealed payload
    /// binds the originating `method` (a request binding), the authenticated
    /// `subject` (a state minted for one principal can't be replayed by
    /// another; `None` for an unauthenticated request), a random id (`jti`)
    /// a [`RequestStateRedeemer`](crate::RequestStateRedeemer) can admit
    /// once, and an expiry.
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
    #[cfg(any(test, fuzzing))]
    pub(crate) fn open(
        &self,
        method: &str,
        subject: Option<&str>,
        token: &str,
    ) -> McpResult<Value> {
        self.open_state(method, subject, token)
            .map(|opened| opened.data)
    }

    /// Open an inbound `requestState`: the embedded handler data, and the id
    /// and expiry it was sealed with.
    ///
    /// The error is deliberately uniform ([`rejected_state`]): a forger
    /// learns nothing about *which* check failed. Opening has no side
    /// effects, so a state opens as often as it is presented until it
    /// expires; at-most-once is a
    /// [`RequestStateRedeemer`](crate::RequestStateRedeemer)'s job.
    pub(crate) fn open_state(
        &self,
        method: &str,
        subject: Option<&str>,
        token: &str,
    ) -> McpResult<OpenedState> {
        let rejected = rejected_state;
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
        let expires_ms = match parsed.get("exp_ms").and_then(Value::as_u64) {
            Some(exp_ms) => exp_ms,
            None => parsed
                .get("exp")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .saturating_mul(1000),
        };
        if expires_ms <= now_ms {
            return Err(rejected());
        }
        let id = match parsed.get("jti") {
            None => None,
            Some(jti) => {
                let jti = jti.as_str().ok_or_else(rejected)?;
                let decoded = URL_SAFE_NO_PAD.decode(jti).map_err(|_| rejected())?;
                if decoded.len() != 16 {
                    return Err(rejected());
                }
                Some(jti.to_owned())
            }
        };
        // An expiry this platform's clock can't hold (Windows' range is far
        // narrower than Unix's) is not one this server issued.
        let expires = UNIX_EPOCH
            .checked_add(Duration::from_millis(expires_ms))
            .ok_or_else(rejected)?;
        Ok(OpenedState {
            data: parsed.get("d").cloned().unwrap_or(Value::Null),
            id,
            expires,
        })
    }
}

/// The one answer to a `requestState` that isn't accepted, whatever the
/// reason.
pub(crate) fn rejected_state() -> McpError {
    McpError::invalid_params("requestState failed verification")
}
