//! Facade smoke tests for the `simd` feature (`DefaultCodec` round-tripping
//! JSON-RPC frames through `sonic-rs` on x86_64/aarch64).

use serde_json::json;
use turbomcp::{Codec, DefaultCodec, JsonRpcMessage, JsonRpcRequest, SerdeJsonCodec};

#[test]
fn simd_default_codec_interoperates_with_serde_json_codec() {
    let request = JsonRpcMessage::Request(JsonRpcRequest::new(
        42,
        "tools/call",
        Some(json!({
            "name": "echo",
            "arguments": { "text": "héllo 🌍", "n": 123, "ok": true }
        })),
    ));

    let simd_bytes = DefaultCodec::default()
        .encode(&request)
        .expect("simd encode");
    let decoded_by_serde: JsonRpcMessage = SerdeJsonCodec
        .decode(&simd_bytes)
        .expect("serde decode simd bytes");
    assert_eq!(decoded_by_serde, request);

    let serde_bytes = SerdeJsonCodec.encode(&request).expect("serde encode");
    let decoded_by_simd: JsonRpcMessage = DefaultCodec::default()
        .decode(&serde_bytes)
        .expect("simd decode serde bytes");
    assert_eq!(decoded_by_simd, request);
}
