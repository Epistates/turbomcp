//! Decoders for wire fields a receiver must read more carefully than serde's
//! defaults do. The generated types point at these by `deserialize_with`
//! (turbomcp-codegen's `lenient` pass), so each holds on every type that
//! carries the field.
//!
//! Numbers are read through [`serde_json::Number`], never a bare `f64`/`u64`:
//! with `serde_json/arbitrary_precision` enabled anywhere in a build (cargo
//! unifies features, so a downstream binary can switch it on), serde replays a
//! decimal it buffered for an untagged enum or a `flatten` as serde_json's
//! private number map. `Number` reads that map; a primitive rejects it, and an
//! annotation `priority: 0.5` failed the whole content block.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::{Number, Value};

/// An `f64` field: read from any JSON number, written as an integer when the
/// value is whole.
///
/// A whole `f64` serializes as `50.0`, so a progress of `50` or a schema's
/// `"minimum": 0` came back respelled, which a proxy must not do and the
/// TypeScript SDK (where every number is a double) never does.
pub(crate) mod float {
    use serde::{Deserializer, Serializer};

    /// # Errors
    /// A value that is not a number, or a number beyond `f64` (which
    /// serde_json rejects without the feature, too).
    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        super::to_f64(<serde_json::Number as serde::Deserialize>::deserialize(
            deserializer,
        )?)
    }

    /// # Errors
    /// Rejects non-finite floats (`NaN`, `±Infinity`), which JSON cannot
    /// represent (`serde_json` would silently emit `null` while `sonic-rs`
    /// errors).
    #[allow(clippy::trivially_copy_pass_by_ref)] // the `serialize_with` signature
    pub(crate) fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error as _;
        if !value.is_finite() {
            return Err(S::Error::custom(format_args!(
                "non-finite float cannot be serialized to JSON: {value}"
            )));
        }
        match super::whole(*value) {
            Some(n) => serializer.serialize_i64(n),
            None => serializer.serialize_f64(*value),
        }
    }
}

/// An `Option<f64>` field, as [`float`]; `null` is absent.
pub(crate) mod option_float {
    use serde::{Deserializer, Serializer};

    /// # Errors
    /// As [`super::float::deserialize`].
    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<f64>, D::Error> {
        <Option<serde_json::Number> as serde::Deserialize>::deserialize(deserializer)?
            .map(super::to_f64)
            .transpose()
    }

    /// # Errors
    /// The serializer's own.
    #[allow(clippy::ref_option)] // the `serialize_with` signature
    pub(crate) fn serialize<S: Serializer>(
        value: &Option<f64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => super::float::serialize(value, serializer),
            None => serializer.serialize_none(),
        }
    }
}

fn to_f64<E: serde::de::Error>(number: Number) -> Result<f64, E> {
    number
        .as_f64()
        .ok_or_else(|| E::custom(format_args!("number out of range: {number}")))
}

/// `value` as an `i64` if it is whole and exactly representable (within
/// ±2^53, past which a double is no longer an exact integer), keeping `-0.0`
/// a float when serializing.
fn whole(value: f64) -> Option<i64> {
    if value == 0.0 && value.is_sign_negative() {
        return None;
    }
    whole_i64(value)
}

/// `value` as an `i64` if it is whole and exactly representable, mapping
/// `-0.0` to `0` (JSON Schema treats `-0.0` as the integer `0`).
pub(crate) fn whole_i64(value: f64) -> Option<i64> {
    const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    // `core` has no `f64::fract`; NaN fails the range check.
    if !(-EXACT..=EXACT).contains(&value) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)] // within 2^53
    let n = value as i64;
    #[allow(clippy::cast_precision_loss)] // within 2^53, exact
    (n as f64 == value).then_some(n)
}

/// An exact JSON integer (no float coercion like `1.0`), read through
/// [`serde_json::Number`] so untagged union arms (`RequestId`, `ProgressToken`,
/// `ElicitResult`) still decode when `serde_json/arbitrary_precision` is on.
///
/// # Errors
/// A value that is not an exact `i64` JSON integer.
pub(crate) fn exact_integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let number = Number::deserialize(deserializer)?;
    number
        .as_i64()
        .ok_or_else(|| D::Error::custom(format_args!("not an exact integer: {number}")))
}

/// A JSON integer, spelled however: JSON Schema counts a number with a zero
/// fractional part as an integer, so `1000.0` is `1000` and `3.5` is an error.
///
/// # Errors
/// A value that is not a whole number within `i64`.
pub(crate) fn integer<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    to_i64(Number::deserialize(deserializer)?)
}

/// An optional JSON integer, as [`integer`]; `null` is absent.
///
/// # Errors
/// As [`integer`].
pub(crate) fn option_integer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<i64>, D::Error> {
    Option::<Number>::deserialize(deserializer)?
        .map(to_i64)
        .transpose()
}

pub(crate) fn number_to_i64(number: &Number) -> Option<i64> {
    number
        .as_i64()
        .or_else(|| number.as_f64().and_then(whole_i64))
}

/// Extract an `i64` from a JSON value, accepting integer JSON numbers as well
/// as exact integral floating-point spellings (e.g. `-32602.0`, `1000.0`,
/// `1e3`) within IEEE 754's exact integer range (`±2^53`).
///
/// Returns `None` for non-numbers, fractional numbers (`1.5`), non-finite
/// values, or numbers outside `i64`.
#[must_use]
pub fn value_as_i64(v: &Value) -> Option<i64> {
    v.as_number().and_then(number_to_i64)
}

/// Extract a `u64` from a JSON value, accepting non-negative integer JSON
/// numbers as well as exact non-negative integral floating-point spellings
/// (e.g. `500.0`, `60000.0`, `1e3`) within IEEE 754's exact integer range
/// (`0..=2^53`).
///
/// Returns `None` for non-numbers, negative numbers, fractional numbers
/// (`1.5`), non-finite values, or numbers outside `u64`.
#[must_use]
pub fn value_as_u64(v: &Value) -> Option<u64> {
    let number = v.as_number()?;
    number.as_u64().or_else(|| {
        number
            .as_f64()
            .and_then(whole_i64)
            .and_then(|n| u64::try_from(n).ok())
    })
}

fn to_i64<E: serde::de::Error>(number: Number) -> Result<i64, E> {
    number_to_i64(&number).ok_or_else(|| E::custom(format_args!("not an integer: {number}")))
}

/// Any JSON value, with a present `null` kept as `Some(Value::Null)`.
///
/// `Option<Value>` alone reads `null` as `None`, so a tool whose structured
/// result is `null` (an `outputSchema` of `["object", "null"]`) arrived as "no
/// structured content", and a proxy re-sent it without the field. Absent is
/// still `None`, through the field's `default`.
///
/// # Errors
/// Input that is not JSON.
#[allow(clippy::unnecessary_wraps)] // the `deserialize_with` signature
pub(crate) fn present<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// `ttlMs`: "A client SHOULD treat a negative `ttlMs` as `0`" (caching), and
/// a JSON number is the same number however it is spelled, so `5000.0` is
/// `5000`. As a plain `u64` either one failed the whole result, so a list
/// call failed over an advisory cache hint.
///
/// # Errors
/// A value that is not a number.
pub(crate) fn ttl_ms<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let number = Number::deserialize(deserializer)?;
    if let Some(ms) = number.as_u64() {
        return Ok(ms);
    }
    if number.as_i64().is_some() {
        return Ok(0); // negative
    }
    let Some(ms) = number.as_f64() else {
        // Under `arbitrary_precision`, a huge negative number like `-1e400`
        // overflows `f64` but is still negative (SHOULD treat as 0).
        if alloc::string::ToString::to_string(&number).starts_with('-') {
            return Ok(0);
        }
        return Err(D::Error::custom(format_args!(
            "ttlMs out of range: {number}"
        )));
    };
    if ms.is_nan() {
        return Err(D::Error::custom("ttlMs cannot be NaN"));
    }
    if ms <= 0.0 {
        return Ok(0);
    }
    if let Some(whole) = whole_i64(ms) {
        return u64::try_from(whole).map_err(|_| D::Error::custom("ttlMs out of range"));
    }
    // Reject positive fractional values (e.g. `1.9`), consistent with `integer`.
    // Huge positive floats above 2^53 are already whole in IEEE 754; saturate.
    const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    if ms < EXACT {
        return Err(D::Error::custom(format_args!(
            "ttlMs must be an integer, got {number}"
        )));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(ms as u64)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{Value, json};

    #[derive(Deserialize)]
    struct Hinted {
        #[serde(rename = "ttlMs", default, deserialize_with = "super::ttl_ms")]
        ttl_ms: u64,
    }

    fn ttl(json: &str) -> u64 {
        serde_json::from_str::<Hinted>(json).unwrap().ttl_ms
    }

    #[test]
    fn negative_and_float_spellings_are_tolerated() {
        assert_eq!(ttl(r#"{"ttlMs": 5000}"#), 5000);
        assert_eq!(ttl(r#"{"ttlMs": 5000.0}"#), 5000);
        assert_eq!(ttl(r#"{"ttlMs": -1}"#), 0);
        assert_eq!(ttl(r#"{"ttlMs": -0.5}"#), 0);
        assert_eq!(ttl(r#"{}"#), 0);
        assert!(serde_json::from_str::<Hinted>(r#"{"ttlMs": "soon"}"#).is_err());
    }

    #[derive(Deserialize, serde::Serialize)]
    struct Floats {
        #[serde(with = "super::float")]
        progress: f64,
        #[serde(
            default,
            with = "super::option_float",
            skip_serializing_if = "Option::is_none"
        )]
        total: Option<f64>,
    }

    #[test]
    fn floats_read_any_number_and_absent_or_null_is_none() {
        let f: Floats = serde_json::from_str(r#"{"progress": 3, "total": 0.5}"#).unwrap();
        assert_eq!((f.progress, f.total), (3.0, Some(0.5)));
        let f: Floats = serde_json::from_str(r#"{"progress": 1.5, "total": null}"#).unwrap();
        assert_eq!(f.total, None);
        let f: Floats = serde_json::from_str(r#"{"progress": 1.5}"#).unwrap();
        assert_eq!(f.total, None);
        assert!(serde_json::from_str::<Floats>(r#"{"progress": "1"}"#).is_err());
    }

    #[test]
    fn whole_floats_are_written_as_integers() {
        let text = |progress, total| serde_json::to_string(&Floats { progress, total }).unwrap();
        assert_eq!(text(50.0, Some(100.0)), r#"{"progress":50,"total":100}"#);
        assert_eq!(text(0.5, None), r#"{"progress":0.5}"#);
        assert_eq!(text(-0.0, None), r#"{"progress":-0.0}"#);
        assert_eq!(text(1e300, None), r#"{"progress":1e+300}"#);
        assert_eq!(text(-3.0, None), r#"{"progress":-3}"#);
    }

    #[derive(Deserialize)]
    struct Counts {
        #[serde(deserialize_with = "super::integer")]
        max_tokens: i64,
        #[serde(default, deserialize_with = "super::option_integer")]
        ttl: Option<i64>,
    }

    #[test]
    fn integers_accept_any_whole_spelling_and_nothing_else() {
        let counts = |s: &str| serde_json::from_str::<Counts>(s);
        let c = counts(r#"{"max_tokens": 1000.0, "ttl": 60000}"#).unwrap();
        assert_eq!((c.max_tokens, c.ttl), (1000, Some(60000)));
        let c = counts(r#"{"max_tokens": -2, "ttl": null}"#).unwrap();
        assert_eq!((c.max_tokens, c.ttl), (-2, None));
        assert_eq!(counts(r#"{"max_tokens": 1e3}"#).unwrap().max_tokens, 1000);
        assert!(counts(r#"{"max_tokens": 3.5}"#).is_err());
        assert!(counts(r#"{"max_tokens": 1e300}"#).is_err());
        assert!(counts(r#"{"max_tokens": "1"}"#).is_err());
    }

    /// On a generated type: `2025-11-25`'s `Task.ttl` is required but
    /// nullable, so it takes a whole float and `null`, and absence still fails.
    #[test]
    fn a_required_nullable_integer_keeps_its_requiredness() {
        let task = |ttl: Option<serde_json::Value>| {
            let mut doc = json!({
                "taskId": "t", "status": "working",
                "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z",
                "pollInterval": 500.0
            });
            if let Some(ttl) = ttl {
                doc["ttl"] = ttl;
            }
            serde_json::from_value::<crate::v2025_11_25::types::Task>(doc)
        };
        let decoded = task(Some(json!(60000.0))).unwrap();
        assert_eq!(
            (decoded.ttl, decoded.poll_interval),
            (Some(60000), Some(500))
        );
        assert_eq!(task(Some(Value::Null)).unwrap().ttl, None);
        assert!(task(None).is_err(), "an absent required ttl decoded");
    }

    #[derive(Deserialize)]
    struct Any {
        #[serde(default, deserialize_with = "super::present")]
        data: Option<Value>,
    }

    #[test]
    fn present_null_is_not_absent() {
        let any = |s| serde_json::from_value::<Any>(s).unwrap().data;
        assert_eq!(any(json!({ "data": null })), Some(Value::Null));
        assert_eq!(any(json!({})), None);
        assert_eq!(any(json!({ "data": [1] })), Some(json!([1])));
    }

    #[test]
    fn value_as_i64_and_u64_accept_exact_integral_floats_and_reject_invalid() {
        assert_eq!(super::value_as_i64(&json!(42)), Some(42));
        assert_eq!(super::value_as_i64(&json!(-32602.0)), Some(-32602));
        assert_eq!(super::value_as_i64(&json!(1e3)), Some(1000));
        assert_eq!(super::value_as_i64(&json!(-0.0)), Some(0));
        assert_eq!(super::value_as_i64(&json!(i64::MIN)), Some(i64::MIN));
        assert_eq!(super::value_as_i64(&json!(i64::MAX)), Some(i64::MAX));
        assert_eq!(super::value_as_i64(&json!(1.5)), None);
        assert_eq!(super::value_as_i64(&json!(1e300)), None);
        assert_eq!(super::value_as_i64(&json!("42")), None);
        assert_eq!(super::value_as_i64(&Value::Null), None);

        assert_eq!(super::value_as_u64(&json!(0)), Some(0));
        assert_eq!(super::value_as_u64(&json!(-0.0)), Some(0));
        assert_eq!(super::value_as_u64(&json!(60000.0)), Some(60_000));
        assert_eq!(super::value_as_u64(&json!(500.0)), Some(500));
        assert_eq!(super::value_as_u64(&json!(1e3)), Some(1000));
        assert_eq!(super::value_as_u64(&json!(u64::MAX)), Some(u64::MAX));
        assert_eq!(super::value_as_u64(&json!(-1)), None);
        assert_eq!(super::value_as_u64(&json!(-1.0)), None);
        assert_eq!(super::value_as_u64(&json!(1.5)), None);
        assert_eq!(super::value_as_u64(&json!(1e300)), None);
        assert_eq!(super::value_as_u64(&json!("500")), None);
    }
}
