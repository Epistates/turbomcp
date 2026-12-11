//! Standard Webhooks signing and verification for Events deliveries.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use subtle::ConstantTimeEq as _;

/// The Standard Webhooks message id header.
pub const WEBHOOK_ID: &str = "webhook-id";
/// The Standard Webhooks timestamp header.
pub const WEBHOOK_TIMESTAMP: &str = "webhook-timestamp";
/// The Standard Webhooks signature header.
pub const WEBHOOK_SIGNATURE: &str = "webhook-signature";
/// The MCP subscription routing header.
pub const SUBSCRIPTION_ID: &str = "X-MCP-Subscription-Id";

/// Generate a fresh `whsec_` secret from 32 CSPRNG bytes.
///
/// # Panics
/// If the operating system random source is unavailable.
#[must_use]
pub fn generate_secret() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS random source is unavailable");
    format!("whsec_{}", BASE64.encode(bytes))
}

/// Decode and validate a Standard Webhooks secret.
#[must_use]
pub fn decode_secret(secret: &str) -> Option<Vec<u8>> {
    let encoded = secret.strip_prefix("whsec_")?;
    let bytes = BASE64.decode(encoded).ok()?;
    (24..=64).contains(&bytes.len()).then_some(bytes)
}

/// Sign `body` for one delivery, returning the `webhook-signature` value.
///
/// `timestamp` is Unix seconds; the signature covers
/// `"{id}.{timestamp}.{body}"` exactly as received on the wire.
///
/// # Panics
/// If `secret` is not a valid HMAC key (it is not, HMAC accepts any length).
#[must_use]
pub fn sign(secret: &[u8], id: &str, timestamp: i64, body: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret)
        .expect("HMAC-SHA256 accepts a key of any length");
    mac.update(id.as_bytes());
    mac.update(b".");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("v1,{}", BASE64.encode(mac.finalize().into_bytes()))
}

/// Verify a space-delimited Standard Webhooks signature header.
///
/// Returns `true` when any `v1,` signature matches. `now` and `tolerance` are
/// compared against `timestamp`; a stale or future timestamp is rejected.
#[must_use]
pub fn verify(
    secret: &[u8],
    id: &str,
    timestamp: i64,
    body: &[u8],
    header: &str,
    now: i64,
    tolerance_secs: i64,
) -> bool {
    if (now - timestamp).abs() > tolerance_secs {
        return false;
    }
    let expected = sign(secret, id, timestamp, body);
    let expected = expected.as_bytes();
    header
        .split(' ')
        .filter(|candidate| candidate.starts_with("v1,"))
        .any(|candidate| candidate.as_bytes().ct_eq(expected).into())
}

/// Verify a signature header against several secrets (rotation grace).
#[must_use]
pub fn verify_any(
    secrets: &[Vec<u8>],
    id: &str,
    timestamp: i64,
    body: &[u8],
    header: &str,
    now: i64,
    tolerance_secs: i64,
) -> bool {
    secrets
        .iter()
        .any(|secret| verify(secret, id, timestamp, body, header, now, tolerance_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_secrets_decode_to_32_bytes() {
        let secret = generate_secret();
        assert!(secret.starts_with("whsec_"));
        assert_eq!(decode_secret(&secret).unwrap().len(), 32);
    }

    #[test]
    fn rejects_malformed_secret_lengths() {
        assert!(decode_secret("whsec_AAAA").is_none());
        assert!(decode_secret("plain").is_none());
        let short = BASE64.encode([0u8; 23]);
        assert!(decode_secret(&format!("whsec_{short}")).is_none());
        let long = BASE64.encode([0u8; 65]);
        assert!(decode_secret(&format!("whsec_{long}")).is_none());
    }

    #[test]
    fn sign_verify_round_trip_and_rotation() {
        let old = decode_secret(&generate_secret()).unwrap();
        let new = decode_secret(&generate_secret()).unwrap();
        let body = br#"{"eventId":"e"}"#;
        let header = format!(
            "{} {}",
            sign(&old, "msg_1", 1_700_000_000, body),
            sign(&new, "msg_1", 1_700_000_000, body)
        );
        assert!(verify_any(
            &[old.clone(), new.clone()],
            "msg_1",
            1_700_000_000,
            body,
            &header,
            1_700_000_100,
            300
        ));
        assert!(!verify_any(
            &[new],
            "msg_1",
            1_700_000_000,
            body,
            &header,
            1_700_001_000,
            300
        ));
    }
}
