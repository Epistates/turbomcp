//! With `arbitrary_precision`, serde replays a decimal it buffered (for an
//! untagged enum or a `flatten`) as serde_json's private number map, which a
//! plain `f64` field rejects. Each case decodes from text, which is where the
//! map comes from, directly and through a buffer.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use turbomcp_protocol::{
    ext_tasks, v2025_06_18::types as v0618, v2025_11_25::types as v1125,
    v2026_07_28::types as v0728,
};

/// Untagged, so serde buffers the input before `T` reads it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Buffered<T> {
    Inner(T),
}

fn decode<T: DeserializeOwned>(text: &str) -> T {
    let Buffered::Inner(_) = serde_json::from_str::<Buffered<T>>(text)
        .unwrap_or_else(|e| panic!("buffered {}: {e}", core::any::type_name::<T>()));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{}: {e}", core::any::type_name::<T>()))
}

#[test]
fn the_feature_is_on() {
    // Only the feature keeps a number as written; without it this is `0.6`.
    let value: serde_json::Value = serde_json::from_str("0.60").unwrap();
    assert_eq!(value.to_string(), "0.60");
}

const BLOCK: &str = r#"{"type":"text","text":"x","annotations":{"priority":0.5}}"#;

#[test]
fn a_content_block_with_a_fractional_priority() {
    decode::<v0618::ContentBlock>(BLOCK);
    decode::<v1125::ContentBlock>(BLOCK);
    let v0728::ContentBlock::TextContent(text) = decode::<v0728::ContentBlock>(BLOCK) else {
        panic!("not a text block");
    };
    assert_eq!(text.annotations.unwrap().priority, Some(0.5));
}

#[test]
fn a_tool_result_carrying_one() {
    let result = format!(r#"{{"content":[{BLOCK}],"resultType":"complete"}}"#);
    decode::<v0618::CallToolResult>(&result);
    decode::<v1125::CallToolResult>(&result);
    decode::<v0728::CallToolResult>(&result);
}

#[test]
fn a_fractional_elicited_value() {
    let result = r#"{"action":"accept","content":{"ratio":3.5,"count":3}}"#;
    decode::<v0618::ElicitResult>(result);
    decode::<v1125::ElicitResult>(result);
    let content = decode::<v0728::ElicitResult>(result).content;
    assert_eq!(
        serde_json::to_string(&content).unwrap(),
        r#"{"count":3,"ratio":3.5}"#
    );
}

#[test]
fn progress_sampling_and_number_schemas() {
    let progress = r#"{"progressToken":"t","progress":0.5,"total":1.5}"#;
    decode::<v0618::ProgressNotificationParams>(progress);
    decode::<v1125::ProgressNotificationParams>(progress);
    decode::<v0728::ProgressNotificationParams>(progress);

    let preferences = r#"{"costPriority":0.25,"speedPriority":0.5,"intelligencePriority":0.75}"#;
    decode::<v0618::ModelPreferences>(preferences);
    decode::<v1125::ModelPreferences>(preferences);
    decode::<v0728::ModelPreferences>(preferences);

    let schema = r#"{"type":"number","minimum":0.5,"maximum":9.5}"#;
    decode::<v0618::NumberSchema>(schema);
    decode::<v1125::NumberSchema>(schema);
    decode::<v0728::NumberSchema>(schema);
}

#[test]
fn a_float_spelled_cache_hint() {
    let result = r#"{"tools":[],"ttlMs":5000.0,"cacheScope":"public","resultType":"complete"}"#;
    assert_eq!(decode::<v0728::ListToolsResult>(result).ttl_ms, 5000);
}

#[test]
fn integer_request_ids_progress_tokens_and_large_elicit_ints_decode() {
    // Core RequestId (directly and buffered) with integer id
    let id = decode::<turbomcp_core::RequestId>("42");
    assert_eq!(id, turbomcp_core::RequestId::Number(42));
    let msg =
        decode::<turbomcp_core::JsonRpcMessage>(r#"{"jsonrpc":"2.0","id":42,"method":"ping"}"#);
    assert!(matches!(
        msg,
        turbomcp_core::JsonRpcMessage::Request(r) if r.id == turbomcp_core::RequestId::Number(42)
    ));

    // Generated RequestId and ProgressToken with integer arms
    decode::<v0618::RequestId>("7");
    decode::<v1125::RequestId>("7");
    decode::<v0728::RequestId>("7");

    let int_progress = r#"{"progressToken":99,"progress":1,"total":2}"#;
    decode::<v0618::ProgressNotificationParams>(int_progress);
    decode::<v1125::ProgressNotificationParams>(int_progress);
    decode::<v0728::ProgressNotificationParams>(int_progress);

    // Exact integer > 2^53 stays Integer(i64) rather than losing precision as f64
    let big = r#"{"action":"accept","content":{"big":9007199254740993}}"#;
    let elicit = decode::<v0728::ElicitResult>(big);
    assert_eq!(
        serde_json::to_string(&elicit.content).unwrap(),
        r#"{"big":9007199254740993}"#
    );
}

#[test]
fn tasks_extension_results() {
    let fields = r#""taskId":"t","status":"working","createdAt":"c","lastUpdatedAt":"c","ttlMs":60000.0,"pollIntervalMs":500.0"#;
    let created =
        decode::<ext_tasks::CreateTaskResult>(&format!(r#"{{"resultType":"task",{fields}}}"#));
    assert_eq!(created.task.ttl_ms, Some(60_000));
    let detailed =
        decode::<ext_tasks::DetailedTask>(&format!(r#"{{"resultType":"complete",{fields}}}"#));
    assert_eq!(detailed.task.poll_interval_ms, Some(500));
}

#[test]
fn float_form_error_codes_and_request_ids_decode_under_arbitrary_precision() {
    assert_eq!(
        decode::<turbomcp_core::RequestId>("1.0"),
        turbomcp_core::RequestId::Number(1)
    );
    assert_eq!(
        decode::<turbomcp_core::RequestId>("1e2"),
        turbomcp_core::RequestId::Number(100)
    );
    assert_eq!(
        decode::<turbomcp_core::RequestId>("-3.0"),
        turbomcp_core::RequestId::Number(-3)
    );
    assert!(serde_json::from_str::<turbomcp_core::RequestId>("1.5").is_err());

    let err = decode::<turbomcp_core::JsonRpcError>(r#"{"code":-32603.0,"message":"boom"}"#);
    assert_eq!(err.code, turbomcp_core::codes::INTERNAL_ERROR);
    let sci = decode::<turbomcp_core::JsonRpcError>(r#"{"code":-3.2603e4,"message":"boom"}"#);
    assert_eq!(sci.code, turbomcp_core::codes::INTERNAL_ERROR);

    let wire_err = decode::<v0728::InternalError>(r#"{"code":-32603.0,"message":"boom"}"#);
    assert_eq!(
        *wire_err.code,
        i64::from(turbomcp_core::codes::INTERNAL_ERROR)
    );
    let wire_url = decode::<v1125::UrlElicitationRequiredErrorError>(
        r#"{"code":-32042.0,"message":"sign in","data":{"elicitations":[]}}"#,
    );
    assert_eq!(
        *wire_url.code,
        i64::from(turbomcp_core::codes::URL_ELICITATION_REQUIRED)
    );

    assert_eq!(
        turbomcp_protocol::lenient::value_as_i64(&serde_json::json!(-32602.0)),
        Some(i64::from(turbomcp_core::codes::INVALID_PARAMS))
    );
    assert_eq!(
        turbomcp_protocol::lenient::value_as_u64(&serde_json::json!(60000.0)),
        Some(60_000)
    );
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn sonic_rs_codec_encodes_valid_json_numbers_under_arbitrary_precision() {
    use turbomcp_core::codec::{Codec, DefaultCodec, SerdeJsonCodec, SonicRsCodec};
    use turbomcp_core::{JsonRpcMessage, JsonRpcRequest};

    let msg: JsonRpcMessage = JsonRpcRequest::new(
        42,
        "tools/call",
        Some(serde_json::json!({
            "name": "quote",
            "arguments": {
                "count": 42,
                "price": 19.95,
                "ttlMs": 60000,
                "neg": -7
            }
        })),
    )
    .into();

    let serde_bytes = SerdeJsonCodec.encode(&msg).expect("serde_json encode");
    let sonic_bytes = SonicRsCodec.encode(&msg).expect("sonic_rs encode");
    let default_bytes = DefaultCodec.encode(&msg).expect("default encode");

    let sonic_text = std::str::from_utf8(&sonic_bytes).expect("utf-8");
    assert!(
        !sonic_text.contains("$serde_json::private::Number"),
        "SonicRsCodec leaked serde_json private number wrapper: {sonic_text}"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&sonic_bytes).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&serde_bytes).unwrap(),
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&default_bytes).unwrap(),
        serde_json::from_slice::<serde_json::Value>(&serde_bytes).unwrap(),
    );
    let back: JsonRpcMessage = SonicRsCodec.decode(&sonic_bytes).expect("sonic_rs decode");
    assert_eq!(back, msg);
}
