//! JSON-RPC 2.0 envelope types — the cross-version stable wire frame.
//!
//! These are the *neutral* envelope shapes (stable since MCP 1.0): request,
//! response, notification, error, and id. Per-version semantic types
//! (`CallToolRequest` etc.) live in `turbomcp-protocol`, not here.
//!
//! **No `Batch` variant.** JSON-RPC batches were added in MCP `2025-03-26` and
//! removed in `2025-06-18`; no supported revision includes them. A received
//! batch is well-formed JSON that is not a valid message: an
//! [`InvalidFrame`] answered with Invalid Request (`-32600`).

use alloc::string::String;
use serde_json::Value;

/// A JSON-RPC request/response correlation id: a string or an integer.
///
/// MCP forbids fractional and null ids; this models the two legal shapes.
/// Implements a custom [`serde::Deserialize`] so integer ids decode identically
/// even when a downstream crate enables `serde_json/arbitrary_precision`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Integer id.
    Number(i64),
    /// String id.
    String(String),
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
                raw.parse::<i64>()
                    .map(RequestId::Number)
                    .map_err(|_| A::Error::custom("request id must be a string or integer"))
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

const JSONRPC_VERSION: &str = "2.0";

fn jsonrpc_version() -> String {
    JSONRPC_VERSION.into()
}

fn is_jsonrpc_version(s: &str) -> bool {
    s == JSONRPC_VERSION
}

/// A JSON-RPC request: has an `id` and a `method`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcRequest {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Correlation id (required for requests).
    pub id: RequestId,
    /// Method name (e.g. `"tools/call"`).
    pub method: String,
    /// Method parameters, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    /// Build a request with the canonical `jsonrpc` field set.
    pub fn new(id: impl Into<RequestId>, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC notification: a `method` with no `id` (no response expected).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcNotification {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Notification method (e.g. `"notifications/cancelled"`).
    pub method: String,
    /// Notification parameters, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    /// Build a notification with the canonical `jsonrpc` field set.
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC error object.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JsonRpcError {
    /// JSON-RPC error code.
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
    /// Always `"2.0"`.
    pub jsonrpc: String,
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
            jsonrpc: jsonrpc_version(),
            id: Some(id.into()),
            result: Some(result),
            error: None,
        }
    }

    /// Build an error response.
    pub fn error(id: impl Into<RequestId>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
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
            jsonrpc: jsonrpc_version(),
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
                let mut jsonrpc: Option<String> = None;
                let mut has_id = false;
                let mut id: Option<RequestId> = None;
                let mut method: Option<String> = None;
                let mut params: Option<Value> = None;
                let mut has_result = false;
                let mut result: Option<Value> = None;
                let mut has_error = false;
                let mut error: Option<JsonRpcError> = None;

                while let Some(key) = map.next_key::<alloc::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "jsonrpc" => {
                            if jsonrpc.is_some() {
                                return Err(A::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value()?);
                        }
                        "id" => {
                            if has_id {
                                return Err(A::Error::duplicate_field("id"));
                            }
                            has_id = true;
                            id = map.next_value()?;
                        }
                        "method" => {
                            if method.is_some() {
                                return Err(A::Error::duplicate_field("method"));
                            }
                            method = Some(map.next_value()?);
                        }
                        "params" => {
                            if params.is_some() {
                                return Err(A::Error::duplicate_field("params"));
                            }
                            params = Some(map.next_value()?);
                        }
                        "result" => {
                            if has_result {
                                return Err(A::Error::duplicate_field("result"));
                            }
                            has_result = true;
                            result = Some(map.next_value()?);
                        }
                        "error" => {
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
                        _ => {
                            let _ = map.next_value::<ValidatedIgnored>()?;
                        }
                    }
                }

                let jsonrpc =
                    jsonrpc.ok_or_else(|| A::Error::custom("JSON-RPC version is required"))?;
                if !is_jsonrpc_version(&jsonrpc) {
                    return Err(A::Error::custom("jsonrpc version must be \"2.0\""));
                }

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
struct ValidatedIgnored;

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
    /// Decode a message from an already-parsed JSON value, or say why it isn't
    /// one in a form that can be answered: the salvaged id and an Invalid
    /// Request (`-32600`) error.
    ///
    /// # Errors
    /// An [`InvalidFrame`] when `value` is JSON but not a valid message.
    pub fn from_value(value: Value) -> Result<Self, InvalidFrame> {
        // Salvage id/response classification before consuming `value`, so the
        // happy path moves payloads out of `value` with zero deep-cloning.
        let salvaged = salvage_invalid(&value);
        let Value::Object(mut map) = value else {
            return Err(salvaged.into_frame("JSON-RPC frame must be an object"));
        };
        let Some(Value::String(jsonrpc)) = map.remove("jsonrpc") else {
            return Err(salvaged.into_frame("JSON-RPC version is required"));
        };
        if !is_jsonrpc_version(&jsonrpc) {
            return Err(salvaged.into_frame("jsonrpc version must be \"2.0\""));
        }
        if let Some(method_val) = map.remove("method") {
            let Value::String(method) = method_val else {
                return Err(salvaged.into_frame("method must be a string"));
            };
            if map.contains_key("result") || map.contains_key("error") {
                return Err(salvaged.into_frame("request cannot contain response fields"));
            }
            let params = map.remove("params");
            if params.as_ref().is_some_and(|p| !p.is_object()) {
                return Err(salvaged.into_frame("params must be an object"));
            }
            if let Some(id_val) = map.remove("id") {
                let id = match id_val {
                    Value::String(s) => RequestId::String(s),
                    Value::Number(n) => match n.as_i64() {
                        Some(i) => RequestId::Number(i),
                        None => {
                            return Err(
                                salvaged.into_frame("request id must be a string or integer")
                            );
                        }
                    },
                    _ => {
                        return Err(salvaged.into_frame("request id must be a string or integer"));
                    }
                };
                Ok(Self::Request(JsonRpcRequest {
                    jsonrpc,
                    id,
                    method,
                    params,
                }))
            } else {
                Ok(Self::Notification(JsonRpcNotification {
                    jsonrpc,
                    method,
                    params,
                }))
            }
        } else {
            if map.contains_key("params") {
                return Err(salvaged.into_frame("response cannot contain params"));
            }
            let result = map.remove("result");
            let error_val = map.remove("error");
            if result.is_some() == error_val.is_some() {
                return Err(salvaged.into_frame("response requires exactly one of result or error"));
            }
            let id = match map.remove("id") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(RequestId::String(s)),
                Some(Value::Number(n)) => match n.as_i64() {
                    Some(i) => Some(RequestId::Number(i)),
                    None => {
                        return Err(salvaged.into_frame("response id must be a string or integer"));
                    }
                },
                Some(_) => {
                    return Err(salvaged.into_frame("response id must be a string or integer"));
                }
            };
            if result.is_some() {
                if id.is_none() {
                    return Err(salvaged.into_frame("a result response requires an id"));
                }
                Ok(Self::Response(JsonRpcResponse {
                    jsonrpc,
                    id,
                    result,
                    error: None,
                }))
            } else {
                let Some(err_val) = error_val else {
                    return Err(salvaged.into_frame("error must be an error object"));
                };
                if err_val.is_null() {
                    return Err(salvaged.into_frame("error must be an error object"));
                }
                let error: JsonRpcError =
                    serde_json::from_value(err_val).map_err(|e| salvaged.into_frame(e))?;
                Ok(Self::Response(JsonRpcResponse {
                    jsonrpc,
                    id,
                    result: None,
                    error: Some(error),
                }))
            }
        }
    }

    /// Validate the `jsonrpc` version field, if present.
    #[must_use]
    pub fn has_valid_version(&self) -> bool {
        let v = match self {
            Self::Request(r) => &r.jsonrpc,
            Self::Notification(n) => &n.jsonrpc,
            Self::Response(r) => &r.jsonrpc,
        };
        is_jsonrpc_version(v)
    }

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

struct SalvagedMeta {
    id: Option<RequestId>,
    is_response: bool,
}

impl SalvagedMeta {
    fn into_frame(self, detail: impl core::fmt::Display) -> InvalidFrame {
        InvalidFrame {
            id: self.id,
            is_response: self.is_response,
            code: crate::codes::INVALID_REQUEST,
            message: alloc::format!("Invalid Request: {detail}"),
        }
    }
}

fn salvage_invalid(value: &Value) -> SalvagedMeta {
    let map = value.as_object();
    let field = |key: &str| map.and_then(|m| m.get(key));
    let id = field("id").and_then(|id| match id {
        Value::String(s) => Some(RequestId::String(s.clone())),
        Value::Number(n) => n.as_i64().map(RequestId::Number),
        _ => None,
    });
    let is_response =
        field("method").is_none() && (field("result").is_some() || field("error").is_some());
    SalvagedMeta { id, is_response }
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

    /// JSON that isn't a valid message: Invalid Request (`-32600`), echoing
    /// the id when one can be read.
    #[must_use]
    pub fn invalid(value: &Value, detail: impl core::fmt::Display) -> Self {
        salvage_invalid(value).into_frame(detail)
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

    /// The error response this frame is owed, or `None` for a broken
    /// response (which is never answered).
    #[must_use]
    pub fn response(&self) -> Option<JsonRpcResponse> {
        if self.is_response {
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
        assert!(m.has_valid_version());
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

    /// The two decoders, one from bytes and one from a parsed value, are
    /// the same rules written twice. They agree on every frame: which kind
    /// of message it is, or that it is refused, with the same id and the
    /// same verdict on whether it was a response.
    #[test]
    fn bytes_and_values_decode_every_frame_alike() {
        use crate::codec::{SerdeJsonCodec, decode_message};
        const ACCEPTED: [&str; 8] = [
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":"a","method":"tools/list","params":{"cursor":"c"}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":-1,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":null}"#,
            r#"{"jsonrpc":"2.0","id":"x","error":{"code":-1,"message":"m","data":null}}"#,
            r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error"}}"#,
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"m"}}"#,
        ];
        const REFUSED: [&str; 20] = [
            r#"{"id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
            r#"{"jsonrpc":2,"id":1,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":5}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","result":{}}"#,
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","error":{"code":1,"message":"m"}}"#,
            r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":18446744073709551615,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{},"params":{}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"m"}}"#,
            r#"{"jsonrpc":"2.0","id":1}"#,
            r#"{"jsonrpc":"2.0","id":1.5,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":[1],"result":{}}"#,
            r#"{"jsonrpc":"2.0","result":{}}"#,
            r#"{"jsonrpc":"2.0","id":null,"result":{}}"#,
            r#"{"jsonrpc":"2.0","id":4,"error":null}"#,
            r#"{"jsonrpc":"2.0","id":4,"error":"x"}"#,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":"x","message":"m"}}"#,
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
            r#""ping""#,
        ];
        for frame in ACCEPTED {
            let from_bytes = decode_message(&SerdeJsonCodec, frame.as_bytes())
                .unwrap_or_else(|e| panic!("bytes refused {frame}: {e}"));
            let value: Value = serde_json::from_str(frame).unwrap();
            let from_value = JsonRpcMessage::from_value(value)
                .unwrap_or_else(|e| panic!("value refused {frame}: {e}"));
            assert_eq!(from_bytes, from_value, "{frame}");
        }
        for frame in REFUSED {
            let from_bytes = decode_message(&SerdeJsonCodec, frame.as_bytes())
                .err()
                .unwrap_or_else(|| panic!("bytes accepted {frame}"));
            let value: Value = serde_json::from_str(frame).unwrap();
            let from_value = JsonRpcMessage::from_value(value.clone())
                .err()
                .unwrap_or_else(|| panic!("value accepted {frame}"));
            assert_eq!(from_bytes.code, crate::codes::INVALID_REQUEST, "{frame}");
            assert_eq!(from_value.code, crate::codes::INVALID_REQUEST, "{frame}");
            assert_eq!(from_bytes.id, from_value.id, "{frame}");
            assert_eq!(from_bytes.is_response, from_value.is_response, "{frame}");
            let invalid = InvalidFrame::invalid(&value, "refused");
            assert_eq!(invalid.id, from_value.id, "{frame}");
            assert_eq!(invalid.is_response, from_value.is_response, "{frame}");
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
        let bad = JsonRpcMessage::from_value(
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":"x"}),
        )
        .unwrap_err();
        assert_eq!(bad.id, Some(RequestId::Number(7)));
        assert_eq!(bad.code, crate::codes::INVALID_REQUEST);
        assert_eq!(bad.response().unwrap().id, Some(RequestId::Number(7)));

        // A batch is JSON, just not a message.
        let batch = JsonRpcMessage::from_value(json!([{"jsonrpc":"2.0","id":1,"method":"ping"}]))
            .unwrap_err();
        assert!(batch.id.is_none() && !batch.is_response);

        // A fractional id can't be echoed.
        let frac = JsonRpcMessage::from_value(json!({"jsonrpc":"2.0","id":1.5,"method":"ping"}))
            .unwrap_err();
        assert!(frac.id.is_none() && frac.response().unwrap().id.is_none());

        // A broken response is never answered.
        let resp =
            JsonRpcMessage::from_value(json!({"jsonrpc":"2.0","id":3,"error":null})).unwrap_err();
        assert!(resp.is_response && resp.response().is_none());
        assert_eq!(resp.id, Some(RequestId::Number(3)));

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
}
