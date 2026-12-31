//! The wire codec layer: `bytes` ↔ typed values. The transport hands the codec
//! *complete* messages (line-delimited for stdio, SSE-event-framed for HTTP);
//! streaming/framing is the transport's job, not the codec's.
//!
//! The seam is a single [`Codec`] trait with two impls:
//!
//! - [`SerdeJsonCodec`] — the portable baseline. Always available, including on
//!   `wasm32`.
#![cfg_attr(
    all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")),
    doc = "- [`SonicRsCodec`] — SIMD-accelerated JSON (behind the `simd` feature, native"
)]
#![cfg_attr(
    not(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64"))),
    doc = "- `SonicRsCodec` — SIMD-accelerated JSON (behind the `simd` feature, native"
)]
//!   `x86_64`/`aarch64` only). [`DefaultCodec`] resolves to this where supported.
//!
//! All codecs are version-independent: they serialize whatever
//! [`serde::Serialize`] value they are given. The per-version typed modules and
//! the [`JsonRpcMessage`] envelope sit above this layer.
//!
//! Both codecs enforce the same maximum JSON nesting depth (128: the 127th
//! nested array or object is accepted, the 128th is rejected), so frames behave
//! identically across portable (`serde_json`) and SIMD (`sonic-rs`) builds.

use alloc::string::{String, ToString};

pub use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{InvalidFrame, JsonRpcMessage};

/// Errors produced while encoding to or decoding from the wire.
///
/// A transport decoding a *message* uses [`decode_message`] instead, which
/// says which of the two JSON-RPC errors a bad frame is owed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecError {
    /// The value could not be serialized to the wire format.
    Encode(String),
    /// The bytes could not be deserialized into the target type.
    Decode(String),
}

impl core::fmt::Display for CodecError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Encode(e) => write!(f, "encode failed: {e}"),
            Self::Decode(e) => write!(f, "decode failed: {e}"),
        }
    }
}

impl core::error::Error for CodecError {}

/// Bytes ↔ typed value, in a single wire format.
///
/// Object-unsafe by design (generic methods); the codec is chosen at builder
/// time as a concrete type and transports are generic over `C: Codec`. This
/// keeps the hot path monomorphized — no `dyn` dispatch per message.
pub trait Codec: Send + Sync + 'static {
    /// Serialize `value` into a freshly allocated [`Bytes`] buffer.
    ///
    /// # Errors
    /// Returns [`CodecError::Encode`] if `value` cannot be represented.
    fn encode<T: Serialize>(&self, value: &T) -> Result<Bytes, CodecError>;

    /// Deserialize a complete message from `bytes`.
    ///
    /// # Errors
    /// Returns [`CodecError::Decode`] on malformed input or type mismatch.
    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, CodecError>;
}

/// Decode one complete frame into a message, or classify why it isn't one.
///
/// Bytes that aren't JSON are a Parse error (`-32700`) with no id; JSON that
/// isn't a valid message (a batch, `"params": "x"`, a fractional id, an
/// envelope key given twice) is an Invalid Request (`-32600`) that echoes
/// the id when it can be read. A
/// leading UTF-8 byte-order mark is skipped: some Windows tooling writes
/// one, and it is never part of a JSON text.
///
/// The fast path is one decode. Only a frame that fails it is parsed again,
/// as a plain value, to find out which error it is owed.
///
/// # Errors
/// The [`InvalidFrame`] describing the error response this frame is owed.
pub fn decode_message<C: Codec>(codec: &C, bytes: &[u8]) -> Result<JsonRpcMessage, InvalidFrame> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    decode_message_no_bom(codec, bytes)
}

fn decode_message_no_bom<C: Codec>(
    codec: &C,
    bytes: &[u8],
) -> Result<JsonRpcMessage, InvalidFrame> {
    match codec.decode::<JsonRpcMessage>(bytes) {
        Ok(msg) => Ok(msg),
        Err(first) => match codec.decode::<ClassifiedFrame>(bytes) {
            // Single streaming pass over the rejected frame: zero DOM
            // allocation, classifies valid-JSON-but-invalid-message (`-32600`)
            // vs unparseable JSON (`-32700`), extracts a unique string/int `id`
            // (dropping `id` if repeated), and detects response- and
            // notification-shaped frames.
            Ok(classified) if classified.is_notification => {
                Err(InvalidFrame::invalid_notification(first))
            }
            Ok(classified) => Err(InvalidFrame {
                id: classified.id,
                is_response: classified.is_response,
                code: crate::codes::INVALID_REQUEST,
                message: alloc::format!("Invalid Request: {first}"),
            }),
            Err(_) => Err(InvalidFrame::unparseable(first)),
        },
    }
}

/// Maximum members in a received JSON-RPC batch. This bounds the span
/// index and the number of messages a single input can generate, in addition
/// to the transport's byte limit.
pub const MAX_BATCH_MEMBERS: usize = 1024;

/// Decode `bytes` as a JSON-RPC batch, one result per member, or `None` when
/// the frame does not begin with an array.
///
/// Only clients speaking `2025-03-26` should use this. A malformed array, an
/// empty batch or more than [`MAX_BATCH_MEMBERS`] members produces one error.
/// A well-formed array preserves member order, duplicate envelope fields and
/// individual decoding errors. Framing uses serde_json's nesting limit even
/// when the member codec allows deeper values.
#[must_use]
pub fn decode_batch<C: Codec>(
    codec: &C,
    bytes: &[u8],
) -> Option<alloc::vec::Vec<Result<JsonRpcMessage, InvalidFrame>>> {
    let spans = batch_spans(bytes, Some(crate::ProtocolVersion::V2025_03_26.as_str()))?;
    Some(match spans {
        Err(error) => alloc::vec![Err(error)],
        Ok(spans) => spans
            .map(|span| decode_message_no_bom(codec, &bytes[span]))
            .collect(),
    })
}

/// Shared by the line and HTTP transports. Validate the entire array before
/// releasing any member, then decode one original slice at a time. The
/// transport already owns the frame and keeps it alive until the last span.
#[doc(hidden)]
#[must_use]
pub fn batch_spans(
    bytes: &[u8],
    version: Option<&str>,
) -> Option<Result<alloc::vec::IntoIter<core::ops::Range<usize>>, InvalidFrame>> {
    let input = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let whitespace = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
    let first = input.iter().position(|b| !whitespace(b))?;
    let rest = input[first..].strip_prefix(b"[")?;
    let invalid = |detail: &str| InvalidFrame {
        id: None,
        is_response: false,
        code: crate::codes::INVALID_REQUEST,
        message: alloc::format!("Invalid Request: {detail}"),
    };
    if version != Some(crate::ProtocolVersion::V2025_03_26.as_str()) {
        return Some(Err(invalid("batch requires negotiated 2025-03-26")));
    }
    let mut start = bytes.len() - rest.len();
    let Some(end) = rest
        .iter()
        .rposition(|b| !whitespace(b))
        .filter(|&i| rest[i] == b']')
    else {
        return Some(Err(InvalidFrame::unparseable("unterminated batch")));
    };
    let mut rest = &rest[..end];
    if rest.iter().all(whitespace) {
        return Some(Err(invalid("empty batch")));
    }
    let mut spans = alloc::vec::Vec::new();
    loop {
        if spans.len() == MAX_BATCH_MEMBERS {
            return Some(Err(invalid("batch member limit exceeded")));
        }
        let mut values = serde_json::Deserializer::from_slice(rest)
            .into_iter::<crate::jsonrpc::ValidatedIgnored>();
        match values.next() {
            Some(Ok(_)) => {}
            Some(Err(error)) => return Some(Err(InvalidFrame::unparseable(error))),
            None => return Some(Err(InvalidFrame::unparseable("missing batch member"))),
        }
        let len = values.byte_offset();
        spans.push(start..start + len);
        rest = &rest[len..];
        let Some(at) = rest.iter().position(|b| !whitespace(b)) else {
            return Some(Ok(spans.into_iter()));
        };
        if rest[at] != b',' {
            return Some(Err(InvalidFrame::unparseable(
                "expected comma between batch members",
            )));
        }
        start += len + at + 1;
        rest = &rest[at + 1..];
    }
}

/// Whether `method` names an MCP or extension notification.
fn is_notification_method(method: &str) -> bool {
    if let Some(rest) = method.strip_prefix("notifications/") {
        return !rest.is_empty();
    }
    method
        .split_once("/notifications/")
        .is_some_and(|(prefix, rest)| !prefix.is_empty() && !rest.is_empty())
}

/// Lightweight single-pass classifier for a frame that failed
/// [`JsonRpcMessage`] decoding. Skips all nested values with `ValidatedIgnored` so
/// malformed frames never allocate a `serde_json::Value` DOM.
struct ClassifiedFrame {
    id: Option<crate::RequestId>,
    is_response: bool,
    is_notification: bool,
}

impl<'de> serde::Deserialize<'de> for ClassifiedFrame {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use crate::jsonrpc::ValidatedIgnored;
        use serde::de::{MapAccess, SeqAccess, Visitor};

        /// Reads a JSON string if the value is one; any other JSON value is
        /// validated without allocating a DOM.
        struct MaybeString(Option<String>);

        impl<'de> serde::Deserialize<'de> for MaybeString {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct S;
                impl<'de> Visitor<'de> for S {
                    type Value = MaybeString;
                    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                        f.write_str("any valid JSON value")
                    }
                    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                        Ok(MaybeString(None))
                    }
                    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                        Ok(MaybeString(None))
                    }
                    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                        Ok(MaybeString(None))
                    }
                    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                        Ok(MaybeString(None))
                    }
                    fn visit_unit<E>(self) -> Result<Self::Value, E> {
                        Ok(MaybeString(None))
                    }
                    fn visit_none<E>(self) -> Result<Self::Value, E> {
                        Ok(MaybeString(None))
                    }
                    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                        Ok(MaybeString(Some(v.into())))
                    }
                    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                        Ok(MaybeString(Some(v)))
                    }
                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut seq: A,
                    ) -> Result<Self::Value, A::Error> {
                        while seq.next_element::<ValidatedIgnored>()?.is_some() {}
                        Ok(MaybeString(None))
                    }
                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Self::Value, A::Error> {
                        while let Some(ValidatedIgnored) = map.next_key::<ValidatedIgnored>()? {
                            let _ = map.next_value::<ValidatedIgnored>()?;
                        }
                        Ok(MaybeString(None))
                    }
                }
                deserializer.deserialize_any(S)
            }
        }

        /// Reads an `id` only if it is a valid `RequestId`; any other JSON
        /// value (null, fractional float, bool, array, object) is validated
        /// without allocating a DOM.
        struct MaybeRequestId(Option<crate::RequestId>);

        impl<'de> serde::Deserialize<'de> for MaybeRequestId {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct IdVisitor;
                impl<'de> Visitor<'de> for IdVisitor {
                    type Value = MaybeRequestId;
                    fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                        f.write_str("any JSON value")
                    }
                    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(Some(crate::RequestId::Number(v))))
                    }
                    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(
                            i64::try_from(v).ok().map(crate::RequestId::Number),
                        ))
                    }
                    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(
                            crate::jsonrpc::whole_f64_to_i64(v).map(crate::RequestId::Number),
                        ))
                    }
                    fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(None))
                    }
                    fn visit_unit<E>(self) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(None))
                    }
                    fn visit_none<E>(self) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(None))
                    }
                    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(Some(crate::RequestId::String(v.into()))))
                    }
                    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                        Ok(MaybeRequestId(Some(crate::RequestId::String(v))))
                    }
                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut seq: A,
                    ) -> Result<Self::Value, A::Error> {
                        while seq.next_element::<ValidatedIgnored>()?.is_some() {}
                        Ok(MaybeRequestId(None))
                    }
                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Self::Value, A::Error> {
                        enum ArbNumKey {
                            Number,
                            Other,
                        }
                        impl<'de> serde::Deserialize<'de> for ArbNumKey {
                            fn deserialize<D: serde::Deserializer<'de>>(
                                deserializer: D,
                            ) -> Result<Self, D::Error> {
                                struct K;
                                impl Visitor<'_> for K {
                                    type Value = ArbNumKey;
                                    fn expecting(
                                        &self,
                                        f: &mut core::fmt::Formatter<'_>,
                                    ) -> core::fmt::Result {
                                        f.write_str("a field name")
                                    }
                                    fn visit_str<E>(self, key: &str) -> Result<Self::Value, E> {
                                        Ok(if key == "$serde_json::private::Number" {
                                            ArbNumKey::Number
                                        } else {
                                            ArbNumKey::Other
                                        })
                                    }
                                }
                                deserializer.deserialize_identifier(K)
                            }
                        }

                        let mut arb_num: Option<String> = None;
                        let mut count = 0usize;
                        while let Some(k) = map.next_key::<ArbNumKey>()? {
                            count += 1;
                            if count == 1 && matches!(k, ArbNumKey::Number) {
                                arb_num = map.next_value::<MaybeString>()?.0;
                            } else {
                                arb_num = None;
                                map.next_value::<ValidatedIgnored>()?;
                            }
                        }
                        let id = arb_num
                            .and_then(|s| crate::jsonrpc::parse_json_i64(&s))
                            .map(crate::RequestId::Number);
                        Ok(MaybeRequestId(id))
                    }
                }
                deserializer.deserialize_any(IdVisitor)
            }
        }

        const NON_OBJECT: ClassifiedFrame = ClassifiedFrame {
            id: None,
            is_response: false,
            is_notification: false,
        };

        struct FrameVisitor;
        impl<'de> Visitor<'de> for FrameVisitor {
            type Value = ClassifiedFrame;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(NON_OBJECT)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<ValidatedIgnored>()?.is_some() {}
                Ok(NON_OBJECT)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                enum FrameKey {
                    JsonRpc,
                    Id,
                    Method,
                    ResultOrError,
                    Other,
                }
                impl<'de> serde::Deserialize<'de> for FrameKey {
                    fn deserialize<D: serde::Deserializer<'de>>(
                        deserializer: D,
                    ) -> Result<Self, D::Error> {
                        struct K;
                        impl Visitor<'_> for K {
                            type Value = FrameKey;
                            fn expecting(
                                &self,
                                f: &mut core::fmt::Formatter<'_>,
                            ) -> core::fmt::Result {
                                f.write_str("a field name")
                            }
                            fn visit_str<E>(self, key: &str) -> Result<Self::Value, E> {
                                Ok(match key {
                                    "jsonrpc" => FrameKey::JsonRpc,
                                    "id" => FrameKey::Id,
                                    "method" => FrameKey::Method,
                                    "result" | "error" => FrameKey::ResultOrError,
                                    _ => FrameKey::Other,
                                })
                            }
                        }
                        deserializer.deserialize_identifier(K)
                    }
                }

                let mut jsonrpc_count = 0u8;
                let mut jsonrpc_v2 = false;
                let mut id: Option<crate::RequestId> = None;
                let mut id_count = 0u8;
                let mut method_count = 0u8;
                let mut is_notif_method = false;
                let mut has_result_or_error = false;
                while let Some(key) = map.next_key::<FrameKey>()? {
                    match key {
                        FrameKey::JsonRpc => {
                            jsonrpc_count = jsonrpc_count.saturating_add(1);
                            let version = map.next_value::<MaybeString>()?.0;
                            jsonrpc_v2 = jsonrpc_count == 1
                                && version.as_deref() == Some(crate::JsonRpcVersion::V2.as_str());
                        }
                        FrameKey::Id => {
                            id_count = id_count.saturating_add(1);
                            let parsed = map.next_value::<MaybeRequestId>()?.0;
                            if id_count == 1 {
                                id = parsed;
                            } else {
                                id = None;
                            }
                        }
                        FrameKey::Method => {
                            method_count = method_count.saturating_add(1);
                            let method = map.next_value::<MaybeString>()?.0;
                            is_notif_method = method_count == 1
                                && method.as_deref().is_some_and(is_notification_method);
                        }
                        FrameKey::ResultOrError => {
                            has_result_or_error = true;
                            map.next_value::<ValidatedIgnored>()?;
                        }
                        FrameKey::Other => {
                            map.next_value::<ValidatedIgnored>()?;
                        }
                    }
                }
                let has_method = method_count > 0;
                Ok(ClassifiedFrame {
                    id: if id_count == 1 { id } else { None },
                    is_response: !has_method && has_result_or_error,
                    is_notification: jsonrpc_v2
                        && id_count == 0
                        && is_notif_method
                        && !has_result_or_error,
                })
            }
        }

        deserializer.deserialize_any(FrameVisitor)
    }
}

/// `serde_json`-backed codec. The portable baseline: available on every target,
/// including `wasm32`, with no SIMD requirement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SerdeJsonCodec;

impl Codec for SerdeJsonCodec {
    fn encode<T: Serialize>(&self, value: &T) -> Result<Bytes, CodecError> {
        serde_json::to_vec(value)
            .map(Bytes::from)
            .map_err(|e| CodecError::Encode(e.to_string()))
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, CodecError> {
        serde_json::from_slice(bytes).map_err(|e| CodecError::Decode(e.to_string()))
    }
}

/// Maximum JSON container nesting depth enforced uniformly across codecs
/// (matching `serde_json`'s default: 127 nested arrays/objects succeed, the
/// 128th fails).
#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
const MAX_NESTING_DEPTH: u8 = 128;

/// Probe once whether `sonic-rs` serializes `serde_json::Number` as raw JSON
/// numbers. When `serde_json/arbitrary_precision` is unified into the build,
/// `serde_json::Number` serializes as a single-field struct
/// `"$serde_json::private::Number"` that `sonic-rs` encodes as a JSON object;
/// in that configuration `SonicRsCodec::encode` falls back to `SerdeJsonCodec`.
#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn sonic_encodes_serde_numbers() -> bool {
    static COMPATIBLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *COMPATIBLE.get_or_init(|| sonic_rs::to_vec(&serde_json::json!(1)).is_ok_and(|b| b == b"1"))
}

/// Zero-copy `serde::Deserializer` wrapper enforcing `serde_json`'s 128-level
/// container nesting cap on `sonic-rs` without an extra scan over the input.
#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod depth_limit {
    use core::fmt;
    use serde::de::{
        self, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess, VariantAccess,
        Visitor,
    };

    pub(super) struct DepthLimitedDeserializer<D> {
        de: D,
        remaining: u8,
    }

    impl<D> DepthLimitedDeserializer<D> {
        pub(super) const fn new(de: D, remaining: u8) -> Self {
            Self { de, remaining }
        }
    }

    fn dec_depth<E: de::Error>(remaining: u8) -> Result<u8, E> {
        remaining
            .checked_sub(1)
            .filter(|&r| r > 0)
            .ok_or_else(|| E::custom("recursion limit exceeded"))
    }

    struct DepthVisitor<V> {
        inner: V,
        remaining: u8,
    }

    struct DepthSeqAccess<A> {
        inner: A,
        remaining: u8,
    }

    struct DepthMapAccess<A> {
        inner: A,
        remaining: u8,
    }

    struct DepthSeed<T> {
        inner: T,
        remaining: u8,
    }

    struct DepthEnumAccess<A> {
        inner: A,
        remaining: u8,
    }

    struct DepthVariantAccess<A> {
        inner: A,
        remaining: u8,
    }

    impl<'de, T: DeserializeSeed<'de>> DeserializeSeed<'de> for DepthSeed<T> {
        type Value = T::Value;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            self.inner
                .deserialize(DepthLimitedDeserializer::new(deserializer, self.remaining))
        }
    }

    impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for DepthSeqAccess<A> {
        type Error = A::Error;

        fn next_element_seed<T: DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, Self::Error> {
            self.inner.next_element_seed(DepthSeed {
                inner: seed,
                remaining: self.remaining,
            })
        }

        fn size_hint(&self) -> Option<usize> {
            self.inner.size_hint()
        }
    }

    impl<'de, A: MapAccess<'de>> MapAccess<'de> for DepthMapAccess<A> {
        type Error = A::Error;

        fn next_key_seed<K: DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, Self::Error> {
            self.inner.next_key_seed(DepthSeed {
                inner: seed,
                remaining: self.remaining,
            })
        }

        fn next_value_seed<V: DeserializeSeed<'de>>(
            &mut self,
            seed: V,
        ) -> Result<V::Value, Self::Error> {
            self.inner.next_value_seed(DepthSeed {
                inner: seed,
                remaining: self.remaining,
            })
        }

        fn next_entry_seed<K: DeserializeSeed<'de>, V: DeserializeSeed<'de>>(
            &mut self,
            kseed: K,
            vseed: V,
        ) -> Result<Option<(K::Value, V::Value)>, Self::Error> {
            self.inner.next_entry_seed(
                DepthSeed {
                    inner: kseed,
                    remaining: self.remaining,
                },
                DepthSeed {
                    inner: vseed,
                    remaining: self.remaining,
                },
            )
        }

        fn size_hint(&self) -> Option<usize> {
            self.inner.size_hint()
        }
    }

    impl<'de, A: EnumAccess<'de>> EnumAccess<'de> for DepthEnumAccess<A> {
        type Error = A::Error;
        type Variant = DepthVariantAccess<A::Variant>;

        fn variant_seed<V: DeserializeSeed<'de>>(
            self,
            seed: V,
        ) -> Result<(V::Value, Self::Variant), Self::Error> {
            let (value, variant) = self.inner.variant_seed(DepthSeed {
                inner: seed,
                remaining: self.remaining,
            })?;
            Ok((
                value,
                DepthVariantAccess {
                    inner: variant,
                    remaining: self.remaining,
                },
            ))
        }
    }

    impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for DepthVariantAccess<A> {
        type Error = A::Error;

        fn unit_variant(self) -> Result<(), Self::Error> {
            self.inner.unit_variant()
        }

        fn newtype_variant_seed<T: DeserializeSeed<'de>>(
            self,
            seed: T,
        ) -> Result<T::Value, Self::Error> {
            let next = dec_depth(self.remaining)?;
            self.inner.newtype_variant_seed(DepthSeed {
                inner: seed,
                remaining: next,
            })
        }

        fn tuple_variant<V: Visitor<'de>>(
            self,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            let next = dec_depth(self.remaining)?;
            self.inner.tuple_variant(
                len,
                DepthVisitor {
                    inner: visitor,
                    remaining: next,
                },
            )
        }

        fn struct_variant<V: Visitor<'de>>(
            self,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            let next = dec_depth(self.remaining)?;
            self.inner.struct_variant(
                fields,
                DepthVisitor {
                    inner: visitor,
                    remaining: next,
                },
            )
        }
    }

    impl<'de, V: Visitor<'de>> Visitor<'de> for DepthVisitor<V> {
        type Value = V::Value;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.inner.expecting(formatter)
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
            self.inner.visit_bool(v)
        }
        fn visit_i8<E: de::Error>(self, v: i8) -> Result<Self::Value, E> {
            self.inner.visit_i8(v)
        }
        fn visit_i16<E: de::Error>(self, v: i16) -> Result<Self::Value, E> {
            self.inner.visit_i16(v)
        }
        fn visit_i32<E: de::Error>(self, v: i32) -> Result<Self::Value, E> {
            self.inner.visit_i32(v)
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            self.inner.visit_i64(v)
        }
        fn visit_i128<E: de::Error>(self, v: i128) -> Result<Self::Value, E> {
            self.inner.visit_i128(v)
        }
        fn visit_u8<E: de::Error>(self, v: u8) -> Result<Self::Value, E> {
            self.inner.visit_u8(v)
        }
        fn visit_u16<E: de::Error>(self, v: u16) -> Result<Self::Value, E> {
            self.inner.visit_u16(v)
        }
        fn visit_u32<E: de::Error>(self, v: u32) -> Result<Self::Value, E> {
            self.inner.visit_u32(v)
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            self.inner.visit_u64(v)
        }
        fn visit_u128<E: de::Error>(self, v: u128) -> Result<Self::Value, E> {
            self.inner.visit_u128(v)
        }
        fn visit_f32<E: de::Error>(self, v: f32) -> Result<Self::Value, E> {
            self.inner.visit_f32(v)
        }
        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            self.inner.visit_f64(v)
        }
        fn visit_char<E: de::Error>(self, v: char) -> Result<Self::Value, E> {
            self.inner.visit_char(v)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            self.inner.visit_str(v)
        }
        fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
            self.inner.visit_borrowed_str(v)
        }
        fn visit_string<E: de::Error>(self, v: alloc::string::String) -> Result<Self::Value, E> {
            self.inner.visit_string(v)
        }
        fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
            self.inner.visit_bytes(v)
        }
        fn visit_borrowed_bytes<E: de::Error>(self, v: &'de [u8]) -> Result<Self::Value, E> {
            self.inner.visit_borrowed_bytes(v)
        }
        fn visit_byte_buf<E: de::Error>(self, v: alloc::vec::Vec<u8>) -> Result<Self::Value, E> {
            self.inner.visit_byte_buf(v)
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            self.inner.visit_none()
        }
        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            self.inner
                .visit_some(DepthLimitedDeserializer::new(deserializer, self.remaining))
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            self.inner.visit_unit()
        }
        fn visit_newtype_struct<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            self.inner
                .visit_newtype_struct(DepthLimitedDeserializer::new(deserializer, self.remaining))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            let next = dec_depth(self.remaining)?;
            self.inner.visit_seq(DepthSeqAccess {
                inner: seq,
                remaining: next,
            })
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            let next = dec_depth(self.remaining)?;
            self.inner.visit_map(DepthMapAccess {
                inner: map,
                remaining: next,
            })
        }
        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
            self.inner.visit_enum(DepthEnumAccess {
                inner: data,
                remaining: self.remaining,
            })
        }
    }

    impl<'de, D: Deserializer<'de>> Deserializer<'de> for DepthLimitedDeserializer<D> {
        type Error = D::Error;

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_any(DepthVisitor {
                inner: visitor,
                remaining: self.remaining,
            })
        }
        fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_bool(visitor)
        }
        fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_i8(visitor)
        }
        fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_i16(visitor)
        }
        fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_i32(visitor)
        }
        fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_i64(visitor)
        }
        fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_i128(visitor)
        }
        fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_u8(visitor)
        }
        fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_u16(visitor)
        }
        fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_u32(visitor)
        }
        fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_u64(visitor)
        }
        fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_u128(visitor)
        }
        fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_f32(visitor)
        }
        fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_f64(visitor)
        }
        fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_char(visitor)
        }
        fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_str(visitor)
        }
        fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_string(visitor)
        }
        fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_bytes(visitor)
        }
        fn deserialize_byte_buf<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_byte_buf(visitor)
        }
        fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_option(DepthVisitor {
                inner: visitor,
                remaining: self.remaining,
            })
        }
        fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_unit(visitor)
        }
        fn deserialize_unit_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_unit_struct(name, visitor)
        }
        fn deserialize_newtype_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_newtype_struct(
                name,
                DepthVisitor {
                    inner: visitor,
                    remaining: self.remaining,
                },
            )
        }
        fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_seq(DepthVisitor {
                inner: visitor,
                remaining: self.remaining,
            })
        }
        fn deserialize_tuple<V: Visitor<'de>>(
            self,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_tuple(
                len,
                DepthVisitor {
                    inner: visitor,
                    remaining: self.remaining,
                },
            )
        }
        fn deserialize_tuple_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_tuple_struct(
                name,
                len,
                DepthVisitor {
                    inner: visitor,
                    remaining: self.remaining,
                },
            )
        }
        fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.de.deserialize_map(DepthVisitor {
                inner: visitor,
                remaining: self.remaining,
            })
        }
        fn deserialize_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_struct(
                name,
                fields,
                DepthVisitor {
                    inner: visitor,
                    remaining: self.remaining,
                },
            )
        }
        fn deserialize_enum<V: Visitor<'de>>(
            self,
            name: &'static str,
            variants: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_enum(
                name,
                variants,
                DepthVisitor {
                    inner: visitor,
                    remaining: self.remaining,
                },
            )
        }
        fn deserialize_identifier<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.de.deserialize_identifier(visitor)
        }
        fn deserialize_ignored_any<V: Visitor<'de>>(
            self,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            // Walk ignored values through `ValidatedIgnored` so ignored keys
            // still obey the 128-level nesting limit rather than `sonic-rs`'s
            // internal skip limit.
            <crate::jsonrpc::ValidatedIgnored as serde::Deserialize>::deserialize(self)?;
            visitor.visit_unit()
        }
        fn is_human_readable(&self) -> bool {
            self.de.is_human_readable()
        }
    }
}

/// SIMD-accelerated JSON codec (`sonic-rs`). Native `x86_64`/`aarch64` only;
/// gated behind the `simd` feature.
#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[cfg_attr(docsrs, doc(cfg(feature = "simd")))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct SonicRsCodec;

#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
impl Codec for SonicRsCodec {
    fn encode<T: Serialize>(&self, value: &T) -> Result<Bytes, CodecError> {
        if !sonic_encodes_serde_numbers() {
            return SerdeJsonCodec.encode(value);
        }
        sonic_rs::to_vec(value)
            .map(Bytes::from)
            .map_err(|e| CodecError::Encode(e.to_string()))
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, CodecError> {
        let text = core::str::from_utf8(bytes).map_err(|e| CodecError::Decode(e.to_string()))?;
        let mut de = sonic_rs::Deserializer::from_str(text);
        let value = T::deserialize(depth_limit::DepthLimitedDeserializer::new(
            &mut de,
            MAX_NESTING_DEPTH,
        ))
        .map_err(|e| CodecError::Decode(e.to_string()))?;
        de.end().map_err(|e| CodecError::Decode(e.to_string()))?;
        Ok(value)
    }
}

/// The codec selected by default for the current build: delegates to
/// `SonicRsCodec` when `simd` is enabled on `x86_64`/`aarch64`, otherwise
/// [`SerdeJsonCodec`]. Wrapped as a concrete newtype so enabling `simd` is
/// strictly additive under Cargo feature unification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct DefaultCodec;

impl Codec for DefaultCodec {
    fn encode<T: Serialize>(&self, value: &T) -> Result<Bytes, CodecError> {
        #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            SonicRsCodec.encode(value)
        }
        #[cfg(not(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            SerdeJsonCodec.encode(value)
        }
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, CodecError> {
        #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            SonicRsCodec.decode(bytes)
        }
        #[cfg(not(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            SerdeJsonCodec.decode(bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsonRpcMessage, JsonRpcRequest, RequestId};
    use alloc::{vec, vec::Vec};

    fn sample() -> JsonRpcMessage {
        JsonRpcRequest::new(1, "tools/list", Some(serde_json::json!({"cursor": "abc"}))).into()
    }

    fn roundtrip<C: Codec>(codec: C) {
        let msg = sample();
        let bytes = codec.encode(&msg).expect("encode");
        let back: JsonRpcMessage = codec.decode(&bytes).expect("decode");
        assert_eq!(msg, back);
    }

    #[test]
    fn serde_json_roundtrips() {
        roundtrip(SerdeJsonCodec);
    }

    #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn sonic_rs_roundtrips() {
        roundtrip(SonicRsCodec);
    }

    #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn codecs_are_byte_compatible() {
        let msg = sample();
        let a = SerdeJsonCodec.encode(&msg).unwrap();
        // Cross-decode: serde_json output parses under sonic-rs.
        let via_sonic: JsonRpcMessage = SonicRsCodec.decode(&a).unwrap();
        assert_eq!(msg, via_sonic);
    }

    #[test]
    fn decode_error_is_reported() {
        let err = SerdeJsonCodec
            .decode::<JsonRpcMessage>(b"{not json")
            .unwrap_err();
        assert!(matches!(err, CodecError::Decode(_)));
    }

    #[test]
    fn decode_message_says_which_error_a_bad_frame_is_owed() {
        use crate::{RequestId, codes};
        let codec = DefaultCodec;

        let garbage = decode_message(&codec, b"Server starting...").unwrap_err();
        assert_eq!(garbage.code, codes::PARSE_ERROR);
        assert!(garbage.id.is_none());

        let bad_params = decode_message(
            &codec,
            br#"{"jsonrpc":"2.0","id":7,"method":"x","params":"s"}"#,
        )
        .unwrap_err();
        assert_eq!(bad_params.code, codes::INVALID_REQUEST);
        assert_eq!(bad_params.id, Some(RequestId::Number(7)));

        let batch =
            decode_message(&codec, br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#).unwrap_err();
        assert_eq!(batch.code, codes::INVALID_REQUEST);

        let with_bom = decode_message(
            &codec,
            b"\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"method\":\"x\"}",
        );
        assert!(matches!(with_bom, Ok(JsonRpcMessage::Notification(_))));
    }

    /// Every kind of JSON value, wherever a frame can hold one: as the frame
    /// itself, as its `id`, and under a key the envelope doesn't define.
    /// The fast path skips an unknown key's value whatever it is; a frame
    /// that fails is classified without building a value, and keeps its id
    /// only when the id is a string or an integer that fits an `i64`.
    #[test]
    fn every_json_value_is_classified_wherever_it_sits() {
        use crate::codes;
        const VALUES: [&str; 10] = [
            "true",
            "7",
            "-7",
            "1.5",
            r#""text""#,
            r#""esc\u0061ped""#,
            "null",
            "[1, -1, 2.5, false, null, \"s\", [], {}]",
            r#"{"a": {"b": [true, -2, 0.5, null]}, "c": "d"}"#,
            "18446744073709551615",
        ];
        for codec_name in ["serde_json", "default"] {
            let decode = |frame: &str| match codec_name {
                "serde_json" => decode_message(&SerdeJsonCodec, frame.as_bytes()),
                _ => decode_message(&DefaultCodec, frame.as_bytes()),
            };
            for value in VALUES {
                // A frame that isn't an object owes Invalid Request, no id.
                let refused = decode(value).unwrap_err();
                assert_eq!(
                    refused.code,
                    codes::INVALID_REQUEST,
                    "{codec_name}: {value}"
                );
                assert_eq!(refused.id, None, "{codec_name}: {value}");
                assert!(!refused.is_response, "{codec_name}: {value}");

                // An unknown key's value never stops a good frame.
                let extra = alloc::format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"ping","x-extra":{value}}}"#
                );
                assert!(
                    matches!(decode(&extra), Ok(JsonRpcMessage::Request(_))),
                    "{codec_name}: {extra}"
                );

                // Nor its classification once the frame is refused.
                let refused_extra = alloc::format!(
                    r#"{{"jsonrpc":"2.0","id":3,"method":"x","params":"s","x-extra":{value}}}"#
                );
                let refused = decode(&refused_extra).unwrap_err();
                assert_eq!(
                    refused.code,
                    codes::INVALID_REQUEST,
                    "{codec_name}: {refused_extra}"
                );
                assert_eq!(
                    refused.id,
                    Some(RequestId::Number(3)),
                    "{codec_name}: {refused_extra}"
                );

                // A refused frame keeps a string or `i64` id, and only that.
                let with_id =
                    alloc::format!(r#"{{"jsonrpc":"2.0","id":{value},"method":"x","params":"s"}}"#);
                let expected = match value {
                    "7" => Some(RequestId::Number(7)),
                    "-7" => Some(RequestId::Number(-7)),
                    r#""text""# => Some(RequestId::String("text".into())),
                    r#""esc\u0061ped""# => Some(RequestId::String("escaped".into())),
                    _ => None,
                };
                let refused = decode(&with_id).unwrap_err();
                assert_eq!(
                    refused.code,
                    codes::INVALID_REQUEST,
                    "{codec_name}: {with_id}"
                );
                assert_eq!(refused.id, expected, "{codec_name}: {with_id}");
            }

            // A refused frame with a result or an error, and no method, is a
            // response: nothing answers it.
            for (frame, is_response) in [
                (r#"{"jsonrpc":"1.0","id":4,"result":{}}"#, true),
                (r#"{"jsonrpc":"2.0","id":4,"error":"bad"}"#, true),
                (
                    r#"{"jsonrpc":"2.0","id":4,"method":"x","result":{}}"#,
                    false,
                ),
            ] {
                let refused = decode(frame).unwrap_err();
                assert_eq!(
                    refused.code,
                    codes::INVALID_REQUEST,
                    "{codec_name}: {frame}"
                );
                assert_eq!(refused.is_response, is_response, "{codec_name}: {frame}");
                assert_eq!(
                    refused.id,
                    Some(RequestId::Number(4)),
                    "{codec_name}: {frame}"
                );
            }
        }
    }

    /// A key the envelope gives twice is refused however the frame is
    /// decoded: a peer reading the first copy and one reading the last would
    /// disagree about what was sent.
    #[test]
    fn a_repeated_envelope_key_is_refused_on_every_path() {
        use crate::codes;
        let frames: [&[u8]; 4] = [
            br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","method":"tools/list"}"#,
            br#"{"jsonrpc":"2.0","method":"x","params":{},"params":{"a":1}}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":{},"result":{"b":2}}"#,
        ];
        for frame in frames {
            let shown = core::str::from_utf8(frame).unwrap();
            assert!(
                SerdeJsonCodec.decode::<JsonRpcMessage>(frame).is_err(),
                "decoded {shown}"
            );
            let refused = decode_message(&SerdeJsonCodec, frame)
                .err()
                .unwrap_or_else(|| panic!("decode_message accepted {shown}"));
            assert_eq!(refused.code, codes::INVALID_REQUEST, "{shown}");
            #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
            assert!(
                decode_message(&SonicRsCodec, frame).is_err(),
                "sonic-rs: {shown}"
            );
        }
    }

    /// JSON-RPC: "If there was an error in detecting the id in the Request
    /// object (e.g. Parse error/Invalid Request), it MUST be Null." A frame
    /// that gives `id` twice has no one id, and a gateway that read the first
    /// couldn't route an error carrying the last; any other repeated key
    /// leaves the id readable.
    #[test]
    fn a_frame_that_repeats_its_id_is_answered_with_none() {
        let repeated_id = br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#;
        let refused = decode_message(&SerdeJsonCodec, repeated_id).unwrap_err();
        assert_eq!(refused.id, None, "{refused:?}");
        let repeated_method = br#"{"jsonrpc":"2.0","id":1,"method":"ping","method":"tools/list"}"#;
        let refused = decode_message(&SerdeJsonCodec, repeated_method).unwrap_err();
        assert_eq!(refused.id, Some(RequestId::Number(1)), "{refused:?}");
        // An `id` nested in `params` is the params' business.
        let nested = br#"{"jsonrpc":"2.0","id":1,"method":"x","params":{"id":2},"params":{}}"#;
        let refused = decode_message(&SerdeJsonCodec, nested).unwrap_err();
        assert_eq!(refused.id, Some(RequestId::Number(1)), "{refused:?}");
        #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
        assert_eq!(
            decode_message(&SonicRsCodec, repeated_id).unwrap_err().id,
            None
        );
    }

    /// A frame is checked whole, its unknown keys included: a lone surrogate,
    /// a byte that isn't UTF-8, or nesting past the depth limit is a Parse
    /// error wherever it sits, as it was when frames were parsed to a value
    /// first.
    #[test]
    fn junk_under_an_unknown_key_is_still_a_parse_error() {
        use crate::codes;
        let deep = alloc::format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"ping","x":{}{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        let mut raw_byte = br#"{"jsonrpc":"2.0","id":1,"method":"ping","x":"a"}"#.to_vec();
        let at = raw_byte.iter().position(|b| *b == b'a').unwrap();
        raw_byte[at] = 0xFF;
        let frames: [&[u8]; 3] = [
            br#"{"jsonrpc":"2.0","id":1,"method":"ping","x":"\ud800"}"#,
            &raw_byte,
            deep.as_bytes(),
        ];
        for frame in frames {
            let refused = decode_message(&SerdeJsonCodec, frame)
                .err()
                .unwrap_or_else(|| panic!("accepted {}", String::from_utf8_lossy(frame)));
            assert_eq!(
                refused.code,
                codes::PARSE_ERROR,
                "{}",
                String::from_utf8_lossy(frame)
            );
        }
    }

    #[test]
    fn a_batch_decodes_member_by_member() {
        assert!(decode_batch(&SerdeJsonCodec, br#"{"jsonrpc":"2.0","method":"x"}"#).is_none());
        let members = decode_batch(
            &SerdeJsonCodec,
            br#" [{"jsonrpc":"2.0","id":1,"method":"ping"},{"id":2},{"jsonrpc":"2.0","method":"n"}]"#,
        )
        .expect("an array is a batch");
        assert_eq!(members.len(), 3);
        assert!(matches!(members[0], Ok(JsonRpcMessage::Request(_))));
        let bad = members[1].as_ref().unwrap_err();
        assert_eq!(bad.code, crate::codes::INVALID_REQUEST);
        assert_eq!(bad.id, Some(RequestId::Number(2)));
        assert!(matches!(members[2], Ok(JsonRpcMessage::Notification(_))));
        let empty = decode_batch(&SerdeJsonCodec, b"[]").unwrap();
        assert_eq!(
            empty[0].as_ref().unwrap_err().code,
            crate::codes::INVALID_REQUEST
        );
        let broken = decode_batch(&SerdeJsonCodec, b"[{").unwrap();
        assert_eq!(
            broken[0].as_ref().unwrap_err().code,
            crate::codes::PARSE_ERROR
        );
    }

    #[test]
    fn batch_framing_preserves_duplicate_fields_and_original_member_boundaries() {
        let bytes = b"\xef\xbb\xbf [  {\"jsonrpc\":\"2.0\",\"id\":1,\"id\":2,\"method\":\"ping\"} ,\n {\"jsonrpc\":\"2.0\",\"method\":\"a,]b\"} ] \r\n";
        let members = decode_batch(&DefaultCodec, bytes).unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].as_ref().unwrap_err().id, None);
        assert_eq!(members[1].as_ref().unwrap().method(), Some("a,]b"));
        assert!(decode_batch(&DefaultCodec, b"\x0c[1]").is_none());
        for invalid in [
            "[1]\x0c",
            "[1,]",
            "[1 2]",
            "[{},[",
            "[{},{}] []",
            "[{},,{}]",
        ] {
            let errors = decode_batch(&DefaultCodec, invalid.as_bytes()).unwrap();
            assert_eq!(errors.len(), 1);
            assert_eq!(
                errors[0].as_ref().unwrap_err().code,
                crate::codes::PARSE_ERROR
            );
        }
    }

    #[test]
    fn batch_member_budget_is_enforced_before_delivery() {
        let mut bytes = alloc::format!("[{}0]", "0,".repeat(MAX_BATCH_MEMBERS - 1));
        assert_eq!(
            batch_spans(bytes.as_bytes(), Some("2025-03-26"))
                .unwrap()
                .unwrap()
                .len(),
            MAX_BATCH_MEMBERS
        );
        bytes.insert_str(1, "0,");
        let errors = decode_batch(&DefaultCodec, bytes.as_bytes()).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].as_ref().unwrap_err().code,
            crate::codes::INVALID_REQUEST
        );
    }

    #[test]
    fn batch_refuses_duplicate_keys_trailing_commas_and_syntax_errors() {
        let dup = br#"[{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}]"#;
        let members = decode_batch(&SerdeJsonCodec, dup).expect("batch");
        assert_eq!(members.len(), 1);
        let refused = members[0].as_ref().unwrap_err();
        assert_eq!(refused.code, crate::codes::INVALID_REQUEST);
        assert_eq!(refused.id, None);

        for bad in [
            &br#"[{"jsonrpc":"2.0","id":1,"method":"ping"},]"#[..],
            &br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}] junk"#[..],
            &br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}, {bad}]"#[..],
            &br#"[{"jsonrpc":"2.0","id":1,"method":"ping"} {"jsonrpc":"2.0","id":2,"method":"ping"}]"#[..],
            b"[\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]",
            &br#"[,{"jsonrpc":"2.0","id":1,"method":"ping"}]"#[..],
        ] {
            let out = decode_batch(&SerdeJsonCodec, bad).expect("batch");
            assert_eq!(out.len(), 1, "{:?}", String::from_utf8_lossy(bad));
            assert_eq!(
                out[0].as_ref().unwrap_err().code,
                crate::codes::PARSE_ERROR,
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        // Form feed is not RFC 8259 whitespace.
        assert!(decode_batch(&SerdeJsonCodec, b"\x0c[]").is_none());
    }

    #[test]
    fn bogus_arbitrary_precision_id_is_invalid_request_not_parse_error() {
        for frame in [
            br#"{"jsonrpc":"2.0","id":{"$serde_json::private::Number":123},"method":"ping"}"#
                .as_slice(),
            br#"{"jsonrpc":"2.0","id":{"$serde_json::private::Number":"+7"},"method":"ping"}"#
                .as_slice(),
        ] {
            let refused = decode_message(&SerdeJsonCodec, frame).unwrap_err();
            assert_eq!(refused.code, crate::codes::INVALID_REQUEST);
            assert_eq!(refused.id, None);
        }
    }

    #[test]
    fn batch_array_is_decode_error() {
        // No `Batch` variant by design: a received JSON-RPC
        // batch is a decode error here (`decode_message` answers it `-32600`).
        let batch = br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#;
        assert!(matches!(
            SerdeJsonCodec.decode::<JsonRpcMessage>(batch),
            Err(CodecError::Decode(_))
        ));
        // The empty batch is likewise invalid.
        assert!(matches!(
            SerdeJsonCodec.decode::<JsonRpcMessage>(b"[]"),
            Err(CodecError::Decode(_))
        ));
        #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            assert!(matches!(
                SonicRsCodec.decode::<JsonRpcMessage>(batch),
                Err(CodecError::Decode(_))
            ));
            assert!(matches!(
                SonicRsCodec.decode::<JsonRpcMessage>(b"[]"),
                Err(CodecError::Decode(_))
            ));
        }
    }

    struct FailingSerialize;
    impl Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("deliberate"))
        }
    }

    #[test]
    fn encode_error_is_reported() {
        let err = SerdeJsonCodec.encode(&FailingSerialize).unwrap_err();
        assert!(matches!(err, CodecError::Encode(_)));
        assert!(err.to_string().starts_with("encode failed:"));
        #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
        assert!(matches!(
            SonicRsCodec.encode(&FailingSerialize),
            Err(CodecError::Encode(_))
        ));
    }

    #[test]
    fn default_codec_round_trips() {
        // Whatever DefaultCodec resolves to on this build, it round-trips.
        roundtrip(DefaultCodec);
    }

    /// Payloads that historically shake out JSON-backend divergence: non-BMP
    /// unicode, escape-heavy strings, integer extremes, high-precision floats,
    /// deep nesting, a large string, and null/absent params.
    fn edge_messages() -> Vec<JsonRpcMessage> {
        let deep = (0..64).fold(
            serde_json::json!("bottom"),
            |inner, _| serde_json::json!({ "d": inner }),
        );
        vec![
            JsonRpcRequest::new(
                i64::MAX,
                "tools/call",
                Some(serde_json::json!({
                    "name": "emoji-🦀-tool",
                    "arguments": {
                        "text": "line1\nline2\ttab \"quoted\" back\\slash \u{0007} ✓ 𝔘𝔫𝔦𝔠𝔬𝔡𝔢 🇺🇳",
                        "zero_width": "a\u{200b}b\u{feff}c",
                    }
                })),
            )
            .into(),
            JsonRpcRequest::new(
                i64::MIN,
                "resources/read",
                Some(serde_json::json!({
                    "ints": [0, -1, i64::MAX, i64::MIN, u32::MAX],
                    "floats": [0.1, -2.5e-308, 1.7976931348623157e308, 42.0],
                })),
            )
            .into(),
            JsonRpcRequest::new("string-id-🔑", "ping", Some(deep)).into(),
            JsonRpcRequest::new(
                7,
                "prompts/get",
                Some(serde_json::json!({ "blob": "x".repeat(64 * 1024) })),
            )
            .into(),
            JsonRpcRequest::new(8, "tools/list", None).into(),
        ]
    }

    #[test]
    fn edge_payloads_roundtrip_under_serde_json() {
        for msg in edge_messages() {
            let bytes = SerdeJsonCodec.encode(&msg).expect("encode");
            let back: JsonRpcMessage = SerdeJsonCodec.decode(&bytes).expect("decode");
            assert_eq!(msg, back);
        }
    }

    /// The `simd` feature swaps `DefaultCodec` to sonic-rs, so byte-level
    /// interchangeability with the serde_json baseline is load-bearing: both
    /// directions must parse the other's output for every edge payload.
    #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn edge_payloads_are_interchangeable_across_codecs() {
        for msg in edge_messages() {
            let via_serde = SerdeJsonCodec.encode(&msg).expect("serde encode");
            let via_sonic = SonicRsCodec.encode(&msg).expect("sonic encode");
            let sonic_reads_serde: JsonRpcMessage = SonicRsCodec
                .decode(&via_serde)
                .expect("sonic decodes serde");
            let serde_reads_sonic: JsonRpcMessage = SerdeJsonCodec
                .decode(&via_sonic)
                .expect("serde decodes sonic");
            assert_eq!(msg, sonic_reads_serde);
            assert_eq!(msg, serde_reads_sonic);
        }
    }

    #[test]
    fn empty_and_truncated_input_are_decode_errors_not_panics() {
        for input in [&b""[..], &b"{"[..], &br#"{"jsonrpc":"2.0","id":1,"met"#[..]] {
            assert!(matches!(
                SerdeJsonCodec.decode::<JsonRpcMessage>(input),
                Err(CodecError::Decode(_))
            ));
            #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
            assert!(matches!(
                SonicRsCodec.decode::<JsonRpcMessage>(input),
                Err(CodecError::Decode(_))
            ));
        }
    }

    /// Both codecs enforce the exact same nesting limit (128): 127 nested
    /// arrays or objects succeed, and the 128th fails on every backend.
    #[test]
    fn nesting_limits_are_pinned() {
        fn nested_arrays(depth: usize) -> alloc::string::String {
            "[".repeat(depth) + &"]".repeat(depth)
        }
        fn nested_objects(depth: usize) -> alloc::string::String {
            r#"{"a":"#.repeat(depth) + "1" + &"}".repeat(depth)
        }
        fn accepts<C: Codec>(codec: &C, input: &str) -> bool {
            codec.decode::<serde_json::Value>(input.as_bytes()).is_ok()
        }
        for (ok, fail) in [
            (nested_arrays(127), nested_arrays(128)),
            (nested_objects(127), nested_objects(128)),
        ] {
            assert!(accepts(&SerdeJsonCodec, &ok));
            assert!(!accepts(&SerdeJsonCodec, &fail));
            #[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                assert!(accepts(&SonicRsCodec, &ok));
                assert!(!accepts(&SonicRsCodec, &fail));
            }
        }
        // Far past the limit, both refuse without exhausting the stack.
        assert!(!accepts(&DefaultCodec, &nested_arrays(100_000)));
    }

    /// RUSTSEC-2026-0650: before `serde_json` 1.0.157, each nested raw-value
    /// wrapper restarted the depth count, so a single frame of nested
    /// wrappers overflowed the stack and aborted the process. The frame must
    /// come back as a value or an error, and so must the params a handler
    /// would convert out of it. Reaching the end of the test is the check.
    /// The dev-dependency turns on `raw_value`, which an application may
    /// enable even though TurboMCP doesn't; without it the wrapper is inert.
    #[test]
    fn nested_raw_value_wrappers_do_not_overflow_the_stack() {
        fn payload(layers: usize) -> alloc::string::String {
            let mut nested = alloc::string::String::from("1");
            for _ in 0..layers {
                let text = alloc::format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
                    .replace('\\', "\\u005c")
                    .replace('"', "\\u0022");
                nested = alloc::format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
            }
            nested
        }
        let frame = alloc::format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}}"#,
            payload(200)
        );
        for decoded in [
            decode_message(&SerdeJsonCodec, frame.as_bytes()),
            decode_message(&DefaultCodec, frame.as_bytes()),
        ] {
            if let Ok(JsonRpcMessage::Request(request)) = decoded {
                let params = request.params.expect("the frame carries params");
                let _ = serde_json::from_value::<serde_json::Value>(params.clone());
                let _ = serde_json::from_str::<serde_json::Value>(&params.to_string());
            }
        }
    }
}
