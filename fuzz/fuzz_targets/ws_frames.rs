#![no_main]
//! WebSocket wire frame parsing + MCP JSON-RPC frame decoding: feeds arbitrary
//! raw RFC 6455 bytes through `tungstenite`'s frame/protocol state machine (in
//! both server and client roles under bounded message/frame limits) and decodes
//! every resulting text/binary payload with `turbomcp_core::codec::decode_message`.
//! None may panic or hang on arbitrary peer input.

use std::io::{self, Cursor, Read, Write};

use libfuzzer_sys::fuzz_target;
use tungstenite::Message;
use tungstenite::protocol::{Role, WebSocket, WebSocketConfig};
use turbomcp_core::codec::{DefaultCodec, decode_message};

struct FuzzIo<'a> {
    reader: Cursor<&'a [u8]>,
}

impl Read for FuzzIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Write for FuzzIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn drive_role(payload: &[u8], role: Role, max_frame: usize, max_message: usize) {
    let config = WebSocketConfig::default()
        .max_frame_size(Some(max_frame))
        .max_message_size(Some(max_message));
    let mut socket = WebSocket::from_raw_socket(
        FuzzIo {
            reader: Cursor::new(payload),
        },
        role,
        Some(config),
    );
    let codec = DefaultCodec;
    for _ in 0..128 {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let _ = decode_message(&codec, text.as_bytes());
            }
            Ok(Message::Binary(bytes)) => {
                let _ = decode_message(&codec, &bytes);
            }
            Ok(Message::Close(_)) => break,
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
            Err(_) => break,
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let [flags, frame_cap, payload @ ..] = data else {
        return;
    };
    let max_frame = usize::from(*frame_cap).max(16) * 4;
    let max_message = max_frame.saturating_mul(2);

    // Exercise both client (unmasked inbound) and server (masked inbound) roles.
    let role = if (*flags & 1) == 0 {
        Role::Server
    } else {
        Role::Client
    };
    drive_role(payload, role, max_frame, max_message);

    // Exercise Sec-WebSocket-Protocol token negotiation parsing.
    if let Ok(header) = std::str::from_utf8(payload) {
        let _has_mcp = header.split(',').any(|token| token.trim() == "mcp");
    }
});
