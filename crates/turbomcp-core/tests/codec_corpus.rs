//! Replay identical frames against each native codec and the portable baseline,
//! verifying differential parity across valid frames, invalid classification,
//! nesting depth limits, duplicate keys, float roundtrips, lone surrogates,
//! and outbound parameter validation.

use serde_json::{Value, json};
use turbomcp_core::codec::{Codec, SerdeJsonCodec, decode_message};
use turbomcp_core::{JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, RequestId, codes};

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

    // Invalid frames: (wire, code, is_response, is_notification, echoed id)
    for (line, code, response, notification, id) in [
        (
            r#"{"jsonrpc":"2.0","id":2,"method":"ping""#,
            codes::PARSE_ERROR,
            false,
            false,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":false}"#,
            codes::INVALID_REQUEST,
            false,
            false,
            Some(3),
        ),
        (
            r#"{"jsonrpc":"2.0","id":4,"result":{},"error":{}}"#,
            codes::INVALID_REQUEST,
            true,
            false,
            Some(4),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
            codes::INVALID_REQUEST,
            false,
            false,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":[]}"#,
            codes::INVALID_REQUEST,
            false,
            true,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","method":"tools/call","params":[]}"#,
            codes::INVALID_REQUEST,
            false,
            false,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":7.0,"method":"tools/call","params":"bad"}"#,
            codes::INVALID_REQUEST,
            false,
            false,
            Some(7),
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","x":"\ud800"}"#,
            codes::PARSE_ERROR,
            false,
            false,
            None,
        ),
    ] {
        let error = decode_message(codec, line.as_bytes()).unwrap_err();
        assert_eq!(error.code, code, "{line}");
        assert_eq!(error.is_response, response, "{line}");
        assert_eq!(error.is_notification(), notification, "{line}");
        assert_eq!(error.id, id.map(Into::into), "{line}");
        assert_eq!(
            error.response().is_none(),
            response || notification,
            "{line}"
        );
    }

    // Float-form error codes and integral float RequestIds decode identically.
    for frame in [
        r#"{"jsonrpc":"2.0","id":1.0,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1e2,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":-3.0,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603.0,"message":"err"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-3.2603e4,"message":"err"}}"#,
    ] {
        assert!(decode_message(codec, frame.as_bytes()).is_ok(), "{frame}");
    }
    for bad in [
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603.5,"message":"err"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":3000000000,"message":"err"}}"#,
    ] {
        assert!(decode_message(codec, bad.as_bytes()).is_err(), "{bad}");
    }

    // Uniform 128-level nesting cap: 127 nested containers succeed, 128th fails.
    let ok_arrays = "[".repeat(127) + &"]".repeat(127);
    let too_deep_arrays = "[".repeat(128) + &"]".repeat(128);
    assert!(codec.decode::<Value>(ok_arrays.as_bytes()).is_ok());
    assert!(codec.decode::<Value>(too_deep_arrays.as_bytes()).is_err());

    let ok_in_frame = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"v":{}{}}}}}"#,
        "[".repeat(125),
        "]".repeat(125)
    );
    let deep_in_frame = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"v":{}{}}}}}"#,
        "[".repeat(126),
        "]".repeat(126)
    );
    assert!(decode_message(codec, ok_in_frame.as_bytes()).is_ok());
    let deep_err = decode_message(codec, deep_in_frame.as_bytes()).unwrap_err();
    assert_eq!(deep_err.code, codes::PARSE_ERROR);

    let deep_unknown = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","x":{}{}}}"#,
        "[".repeat(127),
        "]".repeat(127)
    );
    let deep_unknown_err = decode_message(codec, deep_unknown.as_bytes()).unwrap_err();
    assert_eq!(deep_unknown_err.code, codes::PARSE_ERROR);

    // Outbound serialization omits null params and rejects non-object params.
    let null_req: JsonRpcMessage = JsonRpcRequest::new(1, "ping", Some(Value::Null)).into();
    let encoded = codec.encode(&null_req).unwrap();
    let parsed: Value = serde_json::from_slice(&encoded).unwrap();
    assert!(parsed.get("params").is_none());

    let bad_req: JsonRpcMessage = JsonRpcRequest::new(1, "ping", Some(json!([1]))).into();
    assert!(codec.encode(&bad_req).is_err());
    let bad_notif: JsonRpcMessage =
        JsonRpcNotification::new("notifications/cancelled", Some(json!("x"))).into();
    assert!(codec.encode(&bad_notif).is_err());

    // Float roundtrip edge cases.
    let floats: JsonRpcMessage = JsonRpcRequest::new(
        RequestId::Number(42),
        "tools/call",
        Some(json!({
            "values": [0.1, -2.5e-308, 1.7976931348623157e308, 1e-300, 42.0, -0.0]
        })),
    )
    .into();
    let encoded = codec.encode(&floats).unwrap();
    let back: JsonRpcMessage = codec.decode(&encoded).unwrap();
    assert_eq!(floats, back);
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

#[cfg(all(feature = "simd", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
fn differential_serde_and_sonic_agree_on_every_edge_case() {
    use turbomcp_core::codec::SonicRsCodec;

    let deep_127 = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"a":{}{}}}}}"#,
        "[".repeat(125),
        "]".repeat(125)
    );
    let deep_128 = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"a":{}{}}}}}"#,
        "[".repeat(126),
        "]".repeat(126)
    );
    let cases: [&[u8]; 12] = [
        br#"{"jsonrpc":"2.0","id":1.0,"method":"ping"}"#,
        br#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603.0,"message":"m"}}"#,
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-3.2603e4,"message":"m"}}"#,
        br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603.5,"message":"m"}}"#,
        br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":[]}"#,
        br#"{"jsonrpc":"2.0","method":"tools/call","params":[]}"#,
        br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":"ping","x":"\ud800"}"#,
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"x\":\"\xff\"}",
        deep_127.as_bytes(),
        deep_128.as_bytes(),
    ];

    for raw in cases {
        let a = decode_message(&SerdeJsonCodec, raw);
        let b = decode_message(&SonicRsCodec, raw);
        match (a, b) {
            (Ok(ma), Ok(mb)) => {
                assert_eq!(ma, mb, "{}", String::from_utf8_lossy(raw));
                let ea = SerdeJsonCodec.encode(&ma).unwrap();
                let eb = SonicRsCodec.encode(&mb).unwrap();
                assert_eq!(
                    SonicRsCodec.decode::<JsonRpcMessage>(&ea).unwrap(),
                    SerdeJsonCodec.decode::<JsonRpcMessage>(&eb).unwrap(),
                );
            }
            (Err(ea), Err(eb)) => {
                assert_eq!(ea.code, eb.code, "{}", String::from_utf8_lossy(raw));
                assert_eq!(ea.id, eb.id, "{}", String::from_utf8_lossy(raw));
                assert_eq!(
                    ea.is_response,
                    eb.is_response,
                    "{}",
                    String::from_utf8_lossy(raw)
                );
                assert_eq!(
                    ea.is_notification(),
                    eb.is_notification(),
                    "{}",
                    String::from_utf8_lossy(raw)
                );
                assert_eq!(
                    ea.response().is_none(),
                    eb.response().is_none(),
                    "{}",
                    String::from_utf8_lossy(raw)
                );
            }
            (a, b) => panic!(
                "codec divergence on {}: serde={a:?}, sonic={b:?}",
                String::from_utf8_lossy(raw)
            ),
        }
    }
}
