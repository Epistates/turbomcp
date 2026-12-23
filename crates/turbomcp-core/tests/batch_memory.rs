//! Run the test binary one case per process under a peak RSS monitor with
//! TURBOMCP_BATCH_MAX_FRAME=1 to exercise the default transport frame limit.
//! The normal suite uses a small frame. No second copy of the input is held.

use turbomcp_core::codec::{MAX_BATCH_MEMBERS, SerdeJsonCodec, batch_spans, decode_message};

fn frame_size() -> usize {
    if std::env::var_os("TURBOMCP_BATCH_MAX_FRAME").is_some() {
        64 * 1024 * 1024
    } else {
        128 * 1024
    }
}

fn decode_padded_batch(members: usize) {
    let mut bytes = Vec::with_capacity(frame_size());
    bytes.push(b'[');
    for index in 0..members {
        bytes.extend_from_slice(br#"{"jsonrpc":"2.0","method":"n","params":{"data":""#);
        bytes.resize(frame_size() / members * (index + 1) - 4, b'x');
        bytes.extend_from_slice(b"\"}},");
    }
    *bytes.last_mut().unwrap() = b']';
    assert_eq!(bytes.len(), frame_size());
    let spans = batch_spans(&bytes, Some("2025-03-26")).unwrap().unwrap();
    assert_eq!(spans.len(), members);
    for span in spans {
        let message = decode_message(&SerdeJsonCodec, &bytes[span]).unwrap();
        assert_eq!(message.method(), Some("n"));
    }
}

#[test]
fn one_large_member() {
    decode_padded_batch(1);
}

#[test]
fn maximum_members() {
    decode_padded_batch(MAX_BATCH_MEMBERS);
}

#[test]
fn many_small_members() {
    let mut bytes = vec![b','; frame_size()];
    bytes[0] = b'[';
    for i in (1..bytes.len()).step_by(2) {
        bytes[i] = b'0';
    }
    let end = bytes.len();
    bytes[end - 2..].copy_from_slice(b"] ");
    let error = batch_spans(&bytes, Some("2025-03-26"))
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, turbomcp_core::codes::INVALID_REQUEST);
}
