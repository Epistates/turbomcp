//! Replay identical frames against each native codec and the portable baseline.

use serde_json::Value;
use turbomcp_core::codec::{Codec, SerdeJsonCodec, decode_message};
use turbomcp_core::codes;

fn replay(codec: &impl Codec) {
    let frames = include_str!("fixtures/frames.jsonl");
    assert!(!frames.trim().is_empty());
    for line in frames.lines() {
        let mut expected: Value = serde_json::from_str(line).unwrap();
        // MCP omits an unknown error id. JSON-RPC's explicit null is accepted on input.
        if expected.get("error").is_some() && expected.get("id") == Some(&Value::Null) {
            expected.as_object_mut().unwrap().remove("id");
        }
        let message = decode_message(codec, line.as_bytes()).unwrap();
        let encoded = codec.encode(&message).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&encoded).unwrap(),
            expected,
            "{line}"
        );
    }
    for (line, code, response, id) in [
        (
            r#"{"jsonrpc":"2.0","id":2,"method":"ping""#,
            codes::PARSE_ERROR,
            false,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":false}"#,
            codes::INVALID_REQUEST,
            false,
            Some(3),
        ),
        (
            r#"{"jsonrpc":"2.0","id":4,"result":{},"error":{}}"#,
            codes::INVALID_REQUEST,
            true,
            Some(4),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
            codes::INVALID_REQUEST,
            false,
            None,
        ),
    ] {
        let error = decode_message(codec, line.as_bytes()).unwrap_err();
        assert_eq!(error.code, code, "{line}");
        assert_eq!(error.is_response, response, "{line}");
        assert_eq!(error.id, id.map(Into::into), "{line}");
    }
}

#[test]
fn portable_wire_corpus() {
    replay(&SerdeJsonCodec);
}

#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
fn simd_wire_corpus() {
    replay(&turbomcp_core::codec::SonicRsCodec);
}
