//! JSON-RPC 2.0 envelope types — the cross-version stable wire frame.
//!
//! These are the *neutral* envelope shapes (stable since MCP 1.0): request,
//! response, notification, error, and id. Per-version semantic types
//! (`CallToolRequest` etc.) live in `turbomcp-protocol`, not here.
//!
//! [`JsonRpcMessage`] represents one message. All supported server revisions
//! reject batches as Invalid Request (`-32600`). Clients can use
//! [`decode_batch`](crate::codec::decode_batch) for `2025-03-26`, the only
//! revision that includes JSON-RPC batches.

use alloc::string::String;
use serde_json::Value;

/// A JSON-RPC request/response correlation id: a string or an integer.
///
/// MCP forbids fractional and null ids; this models the two legal shapes.
/// Implements a custom [`serde::Deserialize`] so integer ids (including exact
/// whole floating-point spellings such as `1.0`, `1e2`, or `-3.0` from
/// dynamic-language peers, while rejecting fractional values like `1.5`,
/// `NaN`, and infinities) decode identically even when a downstream crate
/// enables `serde_json/arbitrary_precision`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Integer id.
    Number(i64),
    /// String id.
    String(String),
}

/// Convert `v` to `i64` if it is a finite whole number within IEEE 754's
/// unambiguous safe integer range `[-(2^53 - 1), 2^53 - 1]` (mapping `-0.0`
/// to `0`). Rejecting `±2^53` prevents `9007199254740993.0` (which rounds to
/// `2^53` in IEEE 754) from silently aliasing `9007199254740992`.
pub(crate) fn whole_f64_to_i64(v: f64) -> Option<i64> {
    const MAX_SAFE_INT: f64 = 9_007_199_254_740_991.0; // 2^53 - 1
    // `core` has no `f64::fract`; NaN and ±Infinity fail the range check.
    if !(-MAX_SAFE_INT..=MAX_SAFE_INT).contains(&v) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)] // within ±(2^53 - 1)
    let n = v as i64;
    #[allow(clippy::cast_precision_loss)] // within ±(2^53 - 1), exact
    (n as f64 == v).then_some(n)
}

/// Whether `s` conforms to the RFC 8259 §6 JSON number grammar
/// (`-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`).
fn is_valid_json_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            i += 1;
            while matches!(bytes.get(i), Some(b'0'..=b'9')) {
                i += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while matches!(bytes.get(i), Some(b'0'..=b'9')) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == bytes.len()
}

/// Parse an integer string matching the RFC 8259 JSON number grammar,
/// accepting both exact `i64` decimal integers and exact whole float spellings
/// (e.g. `1.0`, `1e2`, `-32603.0`, `-3.2603e4`) within `±2^53`.
pub(crate) fn parse_json_i64(s: &str) -> Option<i64> {
    if !is_valid_json_number(s) {
        return None;
    }
    s.parse::<i64>()
        .ok()
        .or_else(|| s.parse::<f64>().ok().and_then(whole_f64_to_i64))
}

impl<'de> serde::Deserialize<'de> for RequestId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, Visitor};

        struct RequestIdVisitor;

        impl<'de> Visitor<'de> for RequestIdVisitor {
            type Value = RequestId;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a string or integer request id")
            }

            fn visit_i64<E: Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(RequestId::Number(v))
            }

            fn visit_u64<E: Error>(self, v: u64) -> Result<Self::Value, E> {
                i64::try_from(v)
                    .map(RequestId::Number)
                    .map_err(|_| E::custom("integer request id out of i64 range"))
            }

            fn visit_f64<E: Error>(self, v: f64) -> Result<Self::Value, E> {
                whole_f64_to_i64(v)
                    .map(RequestId::Number)
                    .ok_or_else(|| E::custom("request id must be a string or integer"))
            }

            fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RequestId::String(v.into()))
            }

            fn visit_string<E: Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RequestId::String(v))
            }

            // When `serde_json/arbitrary_precision` is unified into the build,
            // buffered deserialization emits JSON numbers as a single-key map
            // `{"$serde_json::private::Number": "<digits>"}`.
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let Some(key) = map.next_key::<String>()? else {
                    return Err(A::Error::custom("expected a string or integer request id"));
                };
                if key != "$serde_json::private::Number" {
                    return Err(A::Error::custom("expected a string or integer request id"));
                }
                let raw = map.next_value::<String>()?;
                if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(A::Error::custom("expected a string or integer request id"));
                }
                parse_json_i64(&raw)
                    .map(RequestId::Number)
                    .ok_or_else(|| A::Error::custom("request id must be a string or integer"))
            }
        }

        deserializer.deserialize_any(RequestIdVisitor)
    }
}

impl core::fmt::Display for RequestId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::String(s) => f.write_str(s),
        }
    }
}

impl From<i64> for RequestId {
    fn from(n: i64) -> Self {
        Self::Number(n)
    }
}
impl From<String> for RequestId {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}
impl From<&str> for RequestId {
    fn from(s: &str) -> Self {
        Self::String(s.into())
    }
}

/// The JSON-RPC protocol version: the zero-sized type of the `jsonrpc` field.
///
/// A message that type-checks carries the only version JSON-RPC 2.0 permits,
/// so the envelope cannot represent a wrong version and validation cannot be
/// forgotten. It serializes as the string `"2.0"` and deserializes only that
/// string; a missing, non-string, or different value is a decode error.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JsonRpcVersion;

impl JsonRpcVersion {
    /// The one version there is.
    pub const V2: Self = Self;

    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        "2.0"
    }
}

impl core::fmt::Display for JsonRpcVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for JsonRpcVersion {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for JsonRpcVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct VersionVisitor;

        impl serde::de::Visitor<'_> for VersionVisitor {
            type Value = JsonRpcVersion;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("the JSON-RPC version string \"2.0\"")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value == JsonRpcVersion::V2.as_str() {
                    Ok(JsonRpcVersion::V2)
                } else {
                    Err(E::custom("jsonrpc version must be \"2.0\""))
                }
            }
        }

        deserializer.deserialize_str(VersionVisitor)
    }
}

#[allow(clippy::ref_option)] // `skip_serializing_if` signature
fn params_absent(params: &Option<Value>) -> bool {
    matches!(params, None | Some(Value::Null))
}

#[allow(clippy::ref_option)] // `serialize_with` signature
fn serialize_object_params<S: serde::Serializer>(
    params: &Option<Value>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::Serialize as _;
    use serde::ser::Error as _;
    match params {
        None | Some(Value::Null) => serializer.serialize_none(),
        Some(v @ Value::Object(_)) => v.serialize(serializer),
        Some(_) => Err(S::Error::custom("params must be an object")),
    }
}

/// Deserialize a JSON-RPC `error.code` (`i32`), accepting exact whole float
/// spellings (`-32603.0`, `-3.2603e4`) and buffered `serde_json/arbitrary_precision`
/// numbers while rejecting fractional, non-finite, and out-of-`i32`-range values.
fn deserialize_error_code<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<i32, D::Error> {
    use serde::de::{Error, MapAccess, Visitor};

    struct ErrorCodeVisitor;

    impl<'de> Visitor<'de> for ErrorCodeVisitor {
        type Value = i32;

        fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("an integer JSON-RPC error code")
        }

        fn visit_i64<E: Error>(self, v: i64) -> Result<Self::Value, E> {
            i32::try_from(v).map_err(|_| E::custom("error code out of i32 range"))
        }

        fn visit_u64<E: Error>(self, v: u64) -> Result<Self::Value, E> {
            i32::try_from(v).map_err(|_| E::custom("error code out of i32 range"))
        }

        fn visit_f64<E: Error>(self, v: f64) -> Result<Self::Value, E> {
            whole_f64_to_i64(v)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| E::custom("error code must be an integer within i32 range"))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let Some(key) = map.next_key::<String>()? else {
                return Err(A::Error::custom("expected an integer JSON-RPC error code"));
            };
            if key != "$serde_json::private::Number" {
                return Err(A::Error::custom("expected an integer JSON-RPC error code"));
            }
            let raw = map.next_value::<String>()?;
            if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                return Err(A::Error::custom("expected an integer JSON-RPC error code"));
            }
            parse_json_i64(&raw)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| A::Error::custom("error code must be an integer within i32 range"))
        }
    }

    deserializer.deserialize_any(ErrorCodeVisitor)
}

/// A JSON-RPC request: has an `id` and a `method`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcRequest {
    /// Always [`JsonRpcVersion::V2`]; the field exists for the wire shape.
    pub jsonrpc: JsonRpcVersion,
    /// Correlation id (required for requests).
    pub id: RequestId,
    /// Method name (e.g. `"tools/call"`).
    pub method: String,
    /// Method parameters, if any. Must be a JSON object when present; `None`
    /// and `Some(Value::Null)` are omitted on serialization.
    #[serde(
        default,
        skip_serializing_if = "params_absent",
        serialize_with = "serialize_object_params"
    )]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    /// Build a request with the canonical `jsonrpc` field set.
    pub fn new(id: impl Into<RequestId>, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC notification: a `method` with no `id` (no response expected).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcNotification {
    /// Always [`JsonRpcVersion::V2`]; the field exists for the wire shape.
    pub jsonrpc: JsonRpcVersion,
    /// Notification method (e.g. `"notifications/cancelled"`).
    pub method: String,
    /// Notification parameters, if any. Must be a JSON object when present;
    /// `None` and `Some(Value::Null)` are omitted on serialization.
    #[serde(
        default,
        skip_serializing_if = "params_absent",
        serialize_with = "serialize_object_params"
    )]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    /// Build a notification with the canonical `jsonrpc` field set.
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC error object.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcError {
    /// JSON-RPC error code.
    #[serde(deserialize_with = "deserialize_error_code")]
    pub code: i32,
    /// Human-readable message.
    pub message: String,
    /// Optional structured error data. A present `null` is `Some(Value::Null)`:
    /// JSON-RPC allows any value here, and a forwarded error keeps what it said.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub data: Option<Value>,
}

impl core::fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

impl core::error::Error for JsonRpcError {}

/// Any JSON value, keeping a present `null` distinct from an absent field
/// (which the field's `default` makes `None`). The generated wire types use
/// the same rule (`turbomcp_protocol`'s `lenient::present`).
#[allow(clippy::unnecessary_wraps)] // the `deserialize_with` signature
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    <Value as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// A JSON-RPC response: an `id` plus exactly one of `result` / `error`.
///
/// The "exactly one" invariant is enforced by the [`JsonRpcResponse::success`]
/// and [`JsonRpcResponse::error`] constructors.
///
/// The `id` is optional for one case only: an error answering a frame whose
/// id couldn't be read ("except in error cases where the ID could not be read
/// due a malformed request"; the schema's `JSONRPCErrorResponse` has
/// `id?: RequestId`). A success always has one, and decoding enforces that.
/// `"id": null`, which JSON-RPC 2.0 uses for the same case, decodes to `None`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcResponse {
    /// Always [`JsonRpcVersion::V2`]; the field exists for the wire shape.
    pub jsonrpc: JsonRpcVersion,
    /// Correlation id (matches the originating request); `None` only on an
    /// error answering a frame whose id was unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    /// Success payload. A present `null` is `Some(Value::Null)`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub result: Option<Value>,
    /// Error payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// Build a success response.
    pub fn success(id: impl Into<RequestId>, result: Value) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            id: Some(id.into()),
            result: Some(result),
            error: None,
        }
    }

    /// Build an error response.
    pub fn error(id: impl Into<RequestId>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            id: Some(id.into()),
            result: None,
            error: Some(error),
        }
    }

    /// Build an error response for a frame whose id couldn't be read (it
    /// wasn't JSON, or its `id` wasn't a string or integer). The `id` is
    /// omitted, as the schema's `id?: RequestId` allows.
    pub fn error_without_id(error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2,
            id: None,
            result: None,
            error: Some(error),
        }
    }

    /// Whether this response carries an error.
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }
}

/// A single JSON-RPC frame: request, response, or notification.
///
/// The protocol seam is `Service<McpRequest, Response = Option<JsonRpcMessage>>`
/// (notifications produce `None`).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum JsonRpcMessage {
    /// A request (has `id` + `method`).
    Request(JsonRpcRequest),
    /// A notification (has `method`, no `id`).
    Notification(JsonRpcNotification),
    /// A response (has `id`, no `method`).
    Response(JsonRpcResponse),
}

impl<'de> serde::Deserialize<'de> for JsonRpcMessage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MessageVisitor;

        impl<'de> serde::de::Visitor<'de> for MessageVisitor {
            type Value = JsonRpcMessage;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON-RPC 2.0 message object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                let mut jsonrpc: Option<JsonRpcVersion> = None;
                let mut has_id = false;
                let mut id: Option<RequestId> = None;
                let mut method: Option<String> = None;
                let mut params: Option<Value> = None;
                let mut has_result = false;
                let mut result: Option<Value> = None;
                let mut has_error = false;
                let mut error: Option<JsonRpcError> = None;

                enum MessageKey {
                    JsonRpc,
                    Id,
                    Method,
                    Params,
                    Result,
                    Error,
                    Unknown,
                }

                impl<'de> serde::Deserialize<'de> for MessageKey {
                    fn deserialize<D: serde::Deserializer<'de>>(
                        deserializer: D,
                    ) -> Result<Self, D::Error> {
                        struct KeyVisitor;
                        impl serde::de::Visitor<'_> for KeyVisitor {
                            type Value = MessageKey;
                            fn expecting(
                                &self,
                                f: &mut core::fmt::Formatter<'_>,
                            ) -> core::fmt::Result {
                                f.write_str("a JSON-RPC envelope field name")
                            }
                            fn visit_str<E>(self, key: &str) -> Result<Self::Value, E> {
                                Ok(match key {
                                    "jsonrpc" => MessageKey::JsonRpc,
                                    "id" => MessageKey::Id,
                                    "method" => MessageKey::Method,
                                    "params" => MessageKey::Params,
                                    "result" => MessageKey::Result,
                                    "error" => MessageKey::Error,
                                    _ => MessageKey::Unknown,
                                })
                            }
                        }
                        deserializer.deserialize_identifier(KeyVisitor)
                    }
                }

                while let Some(key) = map.next_key::<MessageKey>()? {
                    match key {
                        MessageKey::JsonRpc => {
                            if jsonrpc.is_some() {
                                return Err(A::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value()?);
                        }
                        MessageKey::Id => {
                            if has_id {
                                return Err(A::Error::duplicate_field("id"));
                            }
                            has_id = true;
                            id = map.next_value()?;
                        }
                        MessageKey::Method => {
                            if method.is_some() {
                                return Err(A::Error::duplicate_field("method"));
                            }
                            method = Some(map.next_value()?);
                        }
                        MessageKey::Params => {
                            if params.is_some() {
                                return Err(A::Error::duplicate_field("params"));
                            }
                            params = Some(map.next_value()?);
                        }
                        MessageKey::Result => {
                            if has_result {
                                return Err(A::Error::duplicate_field("result"));
                            }
                            has_result = true;
                            result = Some(map.next_value()?);
                        }
                        MessageKey::Error => {
                            if has_error {
                                return Err(A::Error::duplicate_field("error"));
                            }
                            has_error = true;
                            error = map.next_value()?;
                        }
                        // Validate unknown top-level keys without allocating a
                        // `serde_json::Value` DOM: unlike `IgnoredAny` (which
                        // skips lone surrogates in `serde_json`), `ValidatedIgnored`
                        // visits every string, number, array, and object so bad
                        // UTF-8, lone surrogates, and excess nesting still fail.
                        MessageKey::Unknown => {
                            let _ = map.next_value::<ValidatedIgnored>()?;
                        }
                    }
                }

                let jsonrpc =
                    jsonrpc.ok_or_else(|| A::Error::custom("JSON-RPC version is required"))?;

                if let Some(method) = method {
                    if has_result || has_error {
                        return Err(A::Error::custom("request cannot contain response fields"));
                    }
                    if params.as_ref().is_some_and(|p| !p.is_object()) {
                        return Err(A::Error::custom("params must be an object"));
                    }
                    if has_id {
                        let id = id.ok_or_else(|| {
                            A::Error::custom("request id must be a string or integer")
                        })?;
                        Ok(JsonRpcMessage::Request(JsonRpcRequest {
                            jsonrpc,
                            id,
                            method,
                            params,
                        }))
                    } else {
                        Ok(JsonRpcMessage::Notification(JsonRpcNotification {
                            jsonrpc,
                            method,
                            params,
                        }))
                    }
                } else {
                    if params.is_some() {
                        return Err(A::Error::custom("response cannot contain params"));
                    }
                    if has_result == has_error {
                        return Err(A::Error::custom(
                            "response requires exactly one of result or error",
                        ));
                    }
                    if has_result {
                        if id.is_none() {
                            return Err(A::Error::custom("a result response requires an id"));
                        }
                        Ok(JsonRpcMessage::Response(JsonRpcResponse {
                            jsonrpc,
                            id,
                            result,
                            error: None,
                        }))
                    } else {
                        let error = error
                            .ok_or_else(|| A::Error::custom("error must be an error object"))?;
                        Ok(JsonRpcMessage::Response(JsonRpcResponse {
                            jsonrpc,
                            id,
                            result: None,
                            error: Some(error),
                        }))
                    }
                }
            }
        }

        deserializer.deserialize_map(MessageVisitor)
    }
}

/// Zero-allocation validating visitor for unknown JSON values: forces the
/// deserializer to validate every string (catching lone surrogates and invalid
/// UTF-8), number, and nested container depth without building a `Value` DOM.
/// The envelope decoder skips unknown keys with it, and the codec's
/// classifier skips everything but `id` with it.
pub(crate) struct ValidatedIgnored;

impl<'de> serde::Deserialize<'de> for ValidatedIgnored {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{MapAccess, SeqAccess, Visitor};

        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ValidatedIgnored;
            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("any valid JSON value")
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ValidatedIgnored)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<ValidatedIgnored>()?.is_some() {}
                Ok(ValidatedIgnored)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while let Some(ValidatedIgnored) = map.next_key::<ValidatedIgnored>()? {
                    let _ = map.next_value::<ValidatedIgnored>()?;
                }
                Ok(ValidatedIgnored)
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl JsonRpcMessage {
    /// The method name, for requests and notifications.
    #[must_use]
    pub fn method(&self) -> Option<&str> {
        match self {
            Self::Request(r) => Some(&r.method),
            Self::Notification(n) => Some(&n.method),
            Self::Response(_) => None,
        }
    }
}

/// A frame that arrived whole but isn't a JSON-RPC message this SDK can act
/// on: unparseable bytes, or JSON with the wrong shape.
///
/// One bad frame is the peer's bug, not a broken stream. Newline and message
/// framing both resynchronize at the next frame, so the driver answers this
/// one (when it deserves an answer) and keeps reading, instead of dropping
/// the connection and every request in flight on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidFrame {
    /// The frame's `id`, when it was readable as a string or integer.
    pub id: Option<RequestId>,
    /// Whether the frame looked like a response (`result` or `error`, no
    /// `method`). Nothing answers a response, however broken: doing so is
    /// how two peers end up trading error frames forever.
    pub is_response: bool,
    /// The JSON-RPC error code it is owed: Parse error (`-32700`) or
    /// Invalid Request (`-32600`).
    pub code: i32,
    /// What was wrong.
    pub message: String,
}

impl InvalidFrame {
    /// Bytes that aren't JSON at all: Parse error (`-32700`), no id.
    #[must_use]
    pub fn unparseable(detail: impl core::fmt::Display) -> Self {
        Self {
            id: None,
            is_response: false,
            code: crate::codes::PARSE_ERROR,
            message: alloc::format!("Parse error: {detail}"),
        }
    }

    /// A frame longer than the transport accepts: Invalid Request, no id
    /// (nothing of it was parsed).
    #[must_use]
    pub fn too_large(max_bytes: usize) -> Self {
        Self {
            id: None,
            is_response: false,
            code: crate::codes::INVALID_REQUEST,
            message: alloc::format!("Invalid Request: frame exceeds {max_bytes} bytes"),
        }
    }

    /// A malformed JSON-RPC 2.0 notification (valid JSON, `jsonrpc: "2.0"`,
    /// no `id`, and a notification method). JSON-RPC 2.0 and MCP forbid
    /// replying to notifications, so [`response`](Self::response) returns
    /// `None`.
    #[must_use]
    pub fn invalid_notification(detail: impl core::fmt::Display) -> Self {
        Self {
            id: None,
            is_response: false,
            code: crate::codes::INVALID_REQUEST,
            message: alloc::format!("Invalid Notification: {detail}"),
        }
    }

    /// Whether the frame looked like a malformed notification (`jsonrpc: "2.0"`,
    /// no `id`, and a notification method). Nothing answers a notification.
    #[must_use]
    pub fn is_notification(&self) -> bool {
        !self.is_response && self.id.is_none() && self.message.starts_with("Invalid Notification:")
    }

    /// The error response this frame is owed, or `None` for a broken
    /// response or malformed notification (neither of which is ever answered).
    #[must_use]
    pub fn response(&self) -> Option<JsonRpcResponse> {
        if self.is_response || self.is_notification() {
            return None;
        }
        Some(match &self.id {
            Some(id) => JsonRpcResponse::error(id.clone(), self.error()),
            None => JsonRpcResponse::error_without_id(self.error()),
        })
    }

    /// The error object this frame is owed.
    #[must_use]
    pub fn error(&self) -> JsonRpcError {
        JsonRpcError {
            code: self.code,
            message: self.message.clone(),
            data: None,
        }
    }
}

impl core::fmt::Display for InvalidFrame {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.message)
    }
}

impl core::error::Error for InvalidFrame {}

impl From<JsonRpcRequest> for JsonRpcMessage {
    fn from(r: JsonRpcRequest) -> Self {
        Self::Request(r)
    }
}
impl From<JsonRpcNotification> for JsonRpcMessage {
    fn from(n: JsonRpcNotification) -> Self {
        Self::Notification(n)
    }
}
impl From<JsonRpcResponse> for JsonRpcMessage {
    fn from(r: JsonRpcResponse) -> Self {
        Self::Response(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use serde_json::json;

    /// An untyped integer literal makes an `i64` id, however large: a
    /// `From` impl for a narrower integer would make it fall back to `i32`,
    /// and a literal past `i32::MAX` would stop compiling.
    #[test]
    fn an_integer_literal_id_is_an_i64() {
        assert_eq!(
            RequestId::from(3_000_000_000),
            RequestId::Number(3_000_000_000)
        );
    }

    #[test]
    fn error_data_keeps_null_distinct_from_absent() {
        let code = crate::error::codes::INTERNAL_ERROR;
        let decode = |v: Value| serde_json::from_value::<JsonRpcError>(v).unwrap();
        let null = decode(json!({ "code": code, "message": "x", "data": null }));
        assert_eq!(null.data, Some(Value::Null));
        assert_eq!(serde_json::to_value(&null).unwrap()["data"], Value::Null);
        assert!(serde_json::to_value(&null).unwrap().get("data").is_some());
        let absent = decode(json!({ "code": code, "message": "x" }));
        assert_eq!(absent.data, None);
        assert!(serde_json::to_value(&absent).unwrap().get("data").is_none());
    }

    #[test]
    fn untagged_discriminates_request_notification_response() {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string();
        let notif = json!({"jsonrpc":"2.0","method":"notifications/cancelled"}).to_string();
        let resp = json!({"jsonrpc":"2.0","id":1,"result":{}}).to_string();
        let err = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"x"}}).to_string();

        assert!(matches!(
            serde_json::from_str::<JsonRpcMessage>(&req).unwrap(),
            JsonRpcMessage::Request(_)
        ));
        assert!(matches!(
            serde_json::from_str::<JsonRpcMessage>(&notif).unwrap(),
            JsonRpcMessage::Notification(_)
        ));
        let r: JsonRpcMessage = serde_json::from_str(&resp).unwrap();
        assert!(matches!(r, JsonRpcMessage::Response(ref x) if !x.is_error()));
        let e: JsonRpcMessage = serde_json::from_str(&err).unwrap();
        assert!(matches!(e, JsonRpcMessage::Response(ref x) if x.is_error()));
    }

    #[test]
    fn request_id_accepts_string_and_number() {
        let n: RequestId = serde_json::from_str("7").unwrap();
        assert_eq!(n, RequestId::Number(7));
        let s: RequestId = serde_json::from_str("\"abc\"").unwrap();
        assert_eq!(s, RequestId::String("abc".into()));
    }

    #[test]
    fn request_id_rejects_null_and_fractional() {
        // MCP forbids null and fractional ids (see the RequestId doc).
        assert!(serde_json::from_str::<RequestId>("null").is_err());
        assert!(serde_json::from_str::<RequestId>("1.5").is_err());
    }

    #[test]
    fn invalid_id_is_rejected_without_notification_fallback() {
        for id in [json!(null), json!(1.5), json!({})] {
            assert!(
                serde_json::from_value::<JsonRpcMessage>(
                    json!({"jsonrpc":"2.0","id":id,"method":"ping"})
                )
                .is_err()
            );
        }
    }

    #[test]
    fn version_field_validation() {
        let m: JsonRpcMessage = JsonRpcRequest::new(1, "ping", None).into();
        // The marker is the only version the envelope can hold.
        assert_eq!(m, JsonRpcRequest::new(1, "ping", None).into());
        assert_eq!(
            serde_json::to_value(JsonRpcRequest::new(1, "ping", None)).unwrap()["jsonrpc"],
            "2.0"
        );
        // A wrong version string is rejected at decode time.
        let raw = json!({"jsonrpc":"1.0","id":1,"method":"ping"}).to_string();
        assert!(serde_json::from_str::<JsonRpcMessage>(&raw).is_err());
        let frame = crate::codec::decode_message(&crate::codec::SerdeJsonCodec, raw.as_bytes())
            .unwrap_err();
        assert_eq!(frame.code, crate::codes::INVALID_REQUEST);
        assert_eq!(frame.id, Some(RequestId::Number(1)));
        // A missing version is not silently upgraded.
        let raw = json!({"id":1,"method":"ping"}).to_string();
        assert!(serde_json::from_str::<JsonRpcMessage>(&raw).is_err());
    }

    #[test]
    fn malformed_envelopes_never_fall_back_to_another_message_kind() {
        for raw in [
            json!([]),
            json!(null),
            json!({"jsonrpc":"2.0","method":"ping","params":null}),
            json!({"jsonrpc":"2.0","method":"ping","params":true}),
            json!({"jsonrpc":"2.0","method":"ping","result":{}}),
            json!({"jsonrpc":"2.0","id":1}),
            json!({"jsonrpc":"2.0","id":1,"error":null}),
            json!({"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-1,"message":"bad"}}),
        ] {
            assert!(
                serde_json::from_value::<JsonRpcMessage>(raw.clone()).is_err(),
                "accepted {raw}"
            );
        }
        for result in [json!(null), json!(false), json!([]), json!({"nested":null})] {
            let raw = json!({"jsonrpc":"2.0","id":1,"result":result});
            let decoded: JsonRpcMessage = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), raw);
        }
    }

    /// "Error responses MUST include the same ID as the request they
    /// correspond to (except in error cases where the ID could not be read
    /// due a malformed request)": the schema's `id?` and JSON-RPC's `null`
    /// both decode, and ours goes out with the id absent.
    #[test]
    fn an_error_response_may_omit_its_id() {
        for raw in [
            json!({"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error"}}),
            json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
        ] {
            let JsonRpcMessage::Response(r) = serde_json::from_value(raw).unwrap() else {
                panic!("an id-less error is a response");
            };
            assert!(r.id.is_none() && r.is_error());
        }
        let out = JsonRpcResponse::error_without_id(JsonRpcError {
            code: crate::codes::PARSE_ERROR,
            message: "Parse error".into(),
            data: None,
        });
        assert!(serde_json::to_value(out).unwrap().get("id").is_none());
        // A success always correlates to something.
        for raw in [
            json!({"jsonrpc":"2.0","result":{}}),
            json!({"jsonrpc":"2.0","id":null,"result":{}}),
        ] {
            assert!(serde_json::from_value::<JsonRpcMessage>(raw).is_err());
        }
    }

    /// Every frame is either one kind of message or refused as an Invalid
    /// Request, with the id echoed when it can be read and a response-shaped
    /// frame marked so that nothing answers it.
    #[test]
    fn decode_message_accepts_or_classifies_every_frame() {
        use crate::codec::{SerdeJsonCodec, decode_message};
        const ACCEPTED: [(&str, &str); 8] = [
            (r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#, "request"),
            (
                r#"{"jsonrpc":"2.0","id":"a","method":"tools/list","params":{"cursor":"c"}}"#,
                "request",
            ),
            (
                r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#,
                "notification",
            ),
            (r#"{"jsonrpc":"2.0","id":-1,"result":{}}"#, "response"),
            (r#"{"jsonrpc":"2.0","id":2,"result":null}"#, "response"),
            (
                r#"{"jsonrpc":"2.0","id":"x","error":{"code":-1,"message":"m","data":null}}"#,
                "response",
            ),
            (
                r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error"}}"#,
                "response",
            ),
            (
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"m"}}"#,
                "response",
            ),
        ];
        // The frame, the id it echoes, and whether it is response-shaped.
        const REFUSED: [(&str, Option<i64>, bool); 20] = [
            (r#"{"id":1,"method":"ping"}"#, Some(1), false),
            (
                r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
                Some(1),
                false,
            ),
            (r#"{"jsonrpc":2,"id":1,"method":"ping"}"#, Some(1), false),
            (r#"{"jsonrpc":"2.0","id":1,"method":5}"#, Some(1), false),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"ping","result":{}}"#,
                Some(1),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"ping","error":{"code":1,"message":"m"}}"#,
                Some(1),
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
                None,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":18446744073709551615,"method":"ping"}"#,
                None,
                false,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{},"params":{}}"#,
                Some(1),
                true,
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"m"}}"#,
                Some(1),
                true,
            ),
            (r#"{"jsonrpc":"2.0","id":1}"#, Some(1), false),
            (r#"{"jsonrpc":"2.0","id":1.5,"result":{}}"#, None, true),
            (r#"{"jsonrpc":"2.0","id":[1],"result":{}}"#, None, true),
            (r#"{"jsonrpc":"2.0","result":{}}"#, None, true),
            (r#"{"jsonrpc":"2.0","id":null,"result":{}}"#, None, true),
            (r#"{"jsonrpc":"2.0","id":4,"error":null}"#, Some(4), true),
            (r#"{"jsonrpc":"2.0","id":4,"error":"x"}"#, Some(4), true),
            (
                r#"{"jsonrpc":"2.0","id":4,"error":{"code":"x","message":"m"}}"#,
                Some(4),
                true,
            ),
            (r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#, None, false),
            (r#""ping""#, None, false),
        ];
        for (frame, kind) in ACCEPTED {
            let message = decode_message(&SerdeJsonCodec, frame.as_bytes())
                .unwrap_or_else(|e| panic!("refused {frame}: {e}"));
            let decoded = match message {
                JsonRpcMessage::Request(_) => "request",
                JsonRpcMessage::Notification(_) => "notification",
                JsonRpcMessage::Response(_) => "response",
            };
            assert_eq!(decoded, kind, "{frame}");
        }
        for (frame, id, is_response) in REFUSED {
            let refused = decode_message(&SerdeJsonCodec, frame.as_bytes())
                .err()
                .unwrap_or_else(|| panic!("accepted {frame}"));
            assert_eq!(refused.code, crate::codes::INVALID_REQUEST, "{frame}");
            assert_eq!(refused.id, id.map(RequestId::Number), "{frame}");
            assert_eq!(refused.is_response, is_response, "{frame}");
            assert_eq!(refused.response().is_none(), is_response, "{frame}");
        }
    }

    #[test]
    fn a_frame_too_large_to_read_is_answered_without_an_id() {
        let refused = InvalidFrame::too_large(1024);
        assert_eq!(refused.code, crate::codes::INVALID_REQUEST);
        assert!(refused.to_string().contains("1024 bytes"), "{refused}");
        let response = refused.response().expect("a request is answered");
        assert_eq!(response.id, None);
        assert_eq!(
            response.error.map(|e| e.code),
            Some(crate::codes::INVALID_REQUEST)
        );
    }

    #[test]
    fn a_request_id_displays_as_its_value() {
        assert_eq!(RequestId::from(-3).to_string(), "-3");
        assert_eq!(RequestId::from("abc").to_string(), "abc");
        assert_eq!(RequestId::from(String::from("x y")).to_string(), "x y");
    }

    #[test]
    fn an_invalid_frame_keeps_what_it_can() {
        use crate::codec::{SerdeJsonCodec, decode_message};
        let decode = |frame: Value| {
            decode_message(&SerdeJsonCodec, frame.to_string().as_bytes()).unwrap_err()
        };
        let bad = decode(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":"x"}));
        assert_eq!(bad.id, Some(RequestId::Number(7)));
        assert_eq!(bad.code, crate::codes::INVALID_REQUEST);
        assert_eq!(bad.response().unwrap().id, Some(RequestId::Number(7)));

        // A batch is JSON, just not a message.
        let batch = decode(json!([{"jsonrpc":"2.0","id":1,"method":"ping"}]));
        assert!(batch.id.is_none() && !batch.is_response);

        // A fractional id can't be echoed.
        let frac = decode(json!({"jsonrpc":"2.0","id":1.5,"method":"ping"}));
        assert!(frac.id.is_none() && frac.response().unwrap().id.is_none());

        // A broken response is never answered.
        let resp = decode(json!({"jsonrpc":"2.0","id":3,"error":null}));
        assert!(resp.is_response && resp.response().is_none());
        assert_eq!(resp.id, Some(RequestId::Number(3)));

        let unparseable = decode_message(&SerdeJsonCodec, b"{").unwrap_err();
        assert_eq!(unparseable.code, crate::codes::PARSE_ERROR);
        assert_eq!(
            InvalidFrame::unparseable("eof").code,
            crate::codes::PARSE_ERROR
        );
    }

    #[test]
    fn response_constructors_enforce_one_of() {
        let ok = JsonRpcResponse::success(1, json!({"v":1}));
        assert!(!ok.is_error() && ok.result.is_some() && ok.error.is_none());
        let bad = JsonRpcResponse::error(
            1,
            JsonRpcError {
                code: crate::codes::INTERNAL_ERROR,
                message: "x".into(),
                data: None,
            },
        );
        assert!(bad.is_error() && bad.result.is_none());
    }

    #[test]
    fn request_id_accepts_exact_integral_floats_and_rejects_fractional_or_overflow() {
        for (raw, expected) in [
            ("1.0", 1),
            ("1e2", 100),
            ("-3.0", -3),
            ("-0.0", 0),
            ("9007199254740991.0", 9_007_199_254_740_991),
            ("9007199254740993", 9_007_199_254_740_993),
        ] {
            let id: RequestId = serde_json::from_str(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
            assert_eq!(id, RequestId::Number(expected), "{raw}");
        }
        for bad in [
            "1.5",
            "-3.25",
            "1e300",
            "9007199254740992.0",
            "9007199254740993.0",
            "9007199254740994.0",
            "null",
            "true",
        ] {
            assert!(serde_json::from_str::<RequestId>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn jsonrpc_error_code_accepts_exact_integral_floats_and_rejects_invalid() {
        for (raw_code, expected) in [
            ("-32603", crate::codes::INTERNAL_ERROR),
            ("-32603.0", crate::codes::INTERNAL_ERROR),
            ("-3.2603e4", crate::codes::INTERNAL_ERROR),
            ("-32602.0", crate::codes::INVALID_PARAMS),
            ("0.0", 0),
            ("-0.0", 0),
        ] {
            let frame = alloc::format!(
                r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":{raw_code},"message":"err"}}}}"#
            );
            let JsonRpcMessage::Response(resp) =
                serde_json::from_str(&frame).unwrap_or_else(|e| panic!("{raw_code}: {e}"))
            else {
                panic!("expected response for {raw_code}");
            };
            assert_eq!(resp.error.unwrap().code, expected, "{raw_code}");
        }
        for bad_code in [
            "-32603.5",
            "1.5",
            "3000000000",
            "-3000000000.0",
            "1e20",
            r#""-32603""#,
            "null",
        ] {
            let frame = alloc::format!(r#"{{"code":{bad_code},"message":"err"}}"#);
            assert!(
                serde_json::from_str::<JsonRpcError>(&frame).is_err(),
                "accepted invalid error code {bad_code}"
            );
        }
    }

    #[test]
    fn outbound_serialize_rejects_non_object_params_and_omits_null() {
        let with_null = JsonRpcRequest::new(1, "ping", Some(Value::Null));
        let v = serde_json::to_value(&with_null).unwrap();
        assert!(
            v.get("params").is_none(),
            "null params must be omitted: {v}"
        );

        let notif_null = JsonRpcNotification::new("notifications/initialized", Some(Value::Null));
        let v = serde_json::to_value(&notif_null).unwrap();
        assert!(
            v.get("params").is_none(),
            "null params must be omitted: {v}"
        );

        let with_obj = JsonRpcRequest::new(1, "tools/call", Some(json!({"name": "x"})));
        assert_eq!(
            serde_json::to_value(&with_obj).unwrap()["params"],
            json!({"name": "x"})
        );

        for bad in [json!([1, 2]), json!("str"), json!(42), json!(true)] {
            let req = JsonRpcRequest::new(1, "tools/call", Some(bad.clone()));
            assert!(
                serde_json::to_string(&req).is_err(),
                "serialized non-object request params {bad}"
            );
            let notif = JsonRpcNotification::new("notifications/cancelled", Some(bad.clone()));
            assert!(
                serde_json::to_string(&notif).is_err(),
                "serialized non-object notification params {bad}"
            );
        }
    }

    #[test]
    fn malformed_notification_suppresses_reply_while_malformed_request_keeps_error() {
        use crate::codec::{SerdeJsonCodec, decode_message};

        for notif in [
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":[]}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":null}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":"bad"}"#,
            r#"{"jsonrpc":"2.0","method":"ui/notifications/initialized","params":[]}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{},"params":{}}"#,
        ] {
            let refused = decode_message(&SerdeJsonCodec, notif.as_bytes()).unwrap_err();
            assert_eq!(refused.code, crate::codes::INVALID_REQUEST, "{notif}");
            assert!(!refused.is_response, "{notif}");
            assert!(refused.is_notification(), "{notif}");
            assert!(refused.id.is_none(), "{notif}");
            assert!(refused.response().is_none(), "{notif}");
        }

        // Malformed requests without `id` still receive an id-less -32600 reply.
        for req in [
            r#"{"jsonrpc":"2.0","method":"tools/call","params":[]}"#,
            r#"{"jsonrpc":"1.0","method":"notifications/cancelled","params":[]}"#,
            r#"{"method":"notifications/cancelled","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":null,"method":"notifications/cancelled","params":[]}"#,
        ] {
            let refused = decode_message(&SerdeJsonCodec, req.as_bytes()).unwrap_err();
            assert_eq!(refused.code, crate::codes::INVALID_REQUEST, "{req}");
            assert!(!refused.is_notification(), "{req}");
            let reply = refused.response().expect("request owes error reply");
            assert!(reply.id.is_none(), "{req}");
            assert_eq!(reply.error.unwrap().code, crate::codes::INVALID_REQUEST);
        }

        // A malformed notification that erroneously carries a valid `id` echoes it.
        let with_id = r#"{"jsonrpc":"2.0","id":9,"method":"notifications/cancelled","params":[]}"#;
        let refused = decode_message(&SerdeJsonCodec, with_id.as_bytes()).unwrap_err();
        assert!(!refused.is_notification());
        let reply = refused.response().expect("frame with id owes reply");
        assert_eq!(reply.id, Some(RequestId::Number(9)));
    }
}
