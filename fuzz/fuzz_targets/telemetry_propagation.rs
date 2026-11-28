#![no_main]
//! Untrusted telemetry `_meta` propagation (`traceparent`/`tracestate`/`baggage`),
//! resource URI sanitization, keyed redaction, status-code bucketing, and target
//! extraction. None may panic on arbitrary JSON or UTF-8 inputs.

use libfuzzer_sys::fuzz_target;
use serde_json::{Map, Value};
use turbomcp_telemetry::fuzzing;

fuzz_target!(|input: (Vec<u8>, String, String, i32, [u8; 32])| {
    let (meta_bytes, method, uri, code, key_bytes) = input;
    let meta = match serde_json::from_slice::<Value>(&meta_bytes) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    fuzzing::propagation_and_semconv(&meta, &method, &uri, code, key_bytes);
});
