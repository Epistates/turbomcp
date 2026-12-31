//! Standard Webhooks signing and verification for Events deliveries.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, KeyInit, Mac as _};
use sha2::Sha256;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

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
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *bytes).expect("the OS random source is unavailable");
    format!("whsec_{}", BASE64.encode(*bytes))
}

/// Decode and validate a Standard Webhooks secret.
#[must_use]
pub fn decode_secret(secret: &str) -> Option<Vec<u8>> {
    let encoded = secret.strip_prefix("whsec_")?;
    let bytes = BASE64.decode(encoded).ok()?;
    (24..=64).contains(&bytes.len()).then_some(bytes)
}

/// Format an `i64` into a stack buffer with no heap allocation.
fn format_i64(value: i64, buf: &mut [u8; 20]) -> &[u8] {
    let mut n = value.unsigned_abs();
    let mut pos = buf.len();
    if n == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while n > 0 {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    if value < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..]
}

/// Return `true` when `timestamp` is within `tolerance_secs` of `now` without
/// overflowing on extreme `i64` inputs (e.g. `i64::MIN`).
pub(crate) fn timestamp_within_tolerance(now: i64, timestamp: i64, tolerance_secs: i64) -> bool {
    tolerance_secs >= 0 && now.abs_diff(timestamp) <= tolerance_secs.unsigned_abs()
}

/// Compute the raw HMAC-SHA256 tag for `"{id}.{timestamp}.{body}"`.
fn compute_mac(secret: &[u8], id: &str, timestamp: i64, body: &[u8]) -> [u8; 32] {
    let mut ts_buf = [0u8; 20];
    let ts_bytes = format_i64(timestamp, &mut ts_buf);
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret)
        .expect("HMAC-SHA256 accepts a key of any length");
    mac.update(id.as_bytes());
    mac.update(b".");
    mac.update(ts_bytes);
    mac.update(b".");
    mac.update(body);
    mac.finalize().into_bytes().into()
}

/// Verify a candidate header against a pre-validated timestamp and secret.
fn verify_header(secret: &[u8], id: &str, timestamp: i64, body: &[u8], header: &str) -> bool {
    let tag = compute_mac(secret, id, timestamp, body);
    let mut expected = [0u8; 47];
    expected[..3].copy_from_slice(b"v1,");
    let encoded_len = BASE64
        .encode_slice(tag, &mut expected[3..])
        .expect("44 bytes fits SHA-256 base64");
    debug_assert_eq!(encoded_len, 44);
    let expected_slice = &expected[..3 + encoded_len];
    let mut matched = subtle::Choice::from(0u8);
    for candidate in header.split(' ') {
        if candidate.starts_with("v1,") {
            matched |= candidate.as_bytes().ct_eq(expected_slice);
        }
    }
    matched.into()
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
    let tag = compute_mac(secret, id, timestamp, body);
    format!("v1,{}", BASE64.encode(tag))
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
    if !timestamp_within_tolerance(now, timestamp, tolerance_secs) {
        return false;
    }
    verify_header(secret, id, timestamp, body, header)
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
    verify_any_slices(secrets, id, timestamp, body, header, now, tolerance_secs)
}

/// Verify a signature header against any slice of byte-convertible secrets
/// (such as `Zeroizing<Vec<u8>>`).
#[cfg_attr(not(feature = "client"), allow(dead_code))]
pub(crate) fn verify_any_slices<S: AsRef<[u8]>>(
    secrets: &[S],
    id: &str,
    timestamp: i64,
    body: &[u8],
    header: &str,
    now: i64,
    tolerance_secs: i64,
) -> bool {
    if !timestamp_within_tolerance(now, timestamp, tolerance_secs) {
        return false;
    }
    secrets
        .iter()
        .any(|secret| verify_header(secret.as_ref(), id, timestamp, body, header))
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

    #[test]
    fn extreme_timestamps_and_negative_tolerance_do_not_overflow_or_bypass() {
        let secret = decode_secret(&generate_secret()).unwrap();
        let body = br#"{"eventId":"e"}"#;
        for ts in [i64::MIN, i64::MIN + 1_700_000_000, i64::MAX] {
            let sig = sign(&secret, "msg_1", ts, body);
            assert!(!verify(
                &secret,
                "msg_1",
                ts,
                body,
                &sig,
                1_700_000_000,
                300
            ));
            assert!(!verify_any(
                std::slice::from_ref(&secret),
                "msg_1",
                ts,
                body,
                &sig,
                1_700_000_000,
                300,
            ));
        }
        let sig = sign(&secret, "msg_1", 1_700_000_000, body);
        assert!(!verify(
            &secret,
            "msg_1",
            1_700_000_000,
            body,
            &sig,
            1_700_000_000,
            -1
        ));
        assert!(verify(
            &secret,
            "msg_1",
            0,
            body,
            &sign(&secret, "msg_1", 0, body),
            0,
            0
        ));
    }
}
