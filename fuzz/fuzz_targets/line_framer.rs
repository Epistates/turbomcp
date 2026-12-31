#![no_main]
//! The newline-delimited framer under stdio: arbitrary bytes fed through a
//! fuzz-controlled chunked reader, fuzz-controlled line cap, optional JSON-RPC
//! batch splitting (`with_batches`), and cancel-safe drop/re-poll mid-line.
//! Every outcome is a frame, a recoverable bad frame, or a fatal error; never
//! a panic or a hang.

use std::io;
use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context, Poll};

use libfuzzer_sys::fuzz_target;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::runtime::{Builder, Runtime};
use turbomcp_core::codec::SerdeJsonCodec;
use turbomcp_core::{Extensions, JsonRpcMessage, JsonRpcNotification, ProtocolVersion};
use turbomcp_service::io::{LineTransport, StdioError};
use turbomcp_service::{Transport, WireVersion};

static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    Builder::new_current_thread()
        .build()
        .expect("fuzz runtime must build")
});

struct ChunkedReader {
    data: Vec<u8>,
    pos: usize,
    chunk: usize,
    yield_pending: bool,
    pending_next: bool,
}

impl AsyncRead for ChunkedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.yield_pending {
            let should_yield = self.pending_next;
            self.pending_next = !self.pending_next;
            if should_yield {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
        let start = self.pos;
        let end = self
            .data
            .len()
            .min(start.saturating_add(self.chunk))
            .min(start.saturating_add(buf.remaining()));
        buf.put_slice(&self.data[start..end]);
        self.pos = end;
        Poll::Ready(Ok(()))
    }
}

/// Whether the framer gave up on the stream rather than one frame.
fn is_fatal(error: StdioError) -> bool {
    <LineTransport<tokio::io::BufReader<ChunkedReader>, tokio::io::Sink, SerdeJsonCodec> as Transport>::invalid_frame(error).is_err()
}

fuzz_target!(|data: &[u8]| {
    let [chunk_byte, max_line_byte, flags, payload @ ..] = data else {
        return;
    };
    let chunk = usize::from(*chunk_byte).max(1);
    let max_line_bytes = usize::from(*max_line_byte).max(1);
    let enable_batches = (*flags & 0x01) != 0;
    let cancel_re_poll = (*flags & 0x02) != 0;
    let yield_pending = (*flags & 0x04) != 0;
    let negotiate_batch_version = (*flags & 0x08) != 0;
    let owned_payload = payload.to_vec();

    RUNTIME.block_on(async move {
        let reader = tokio::io::BufReader::with_capacity(
            chunk.min(64),
            ChunkedReader {
                data: owned_payload,
                pos: 0,
                chunk,
                yield_pending: yield_pending || cancel_re_poll,
                pending_next: true,
            },
        );
        let mut transport = LineTransport::new(reader, tokio::io::sink(), SerdeJsonCodec)
            .with_max_line_bytes(max_line_bytes);
        if enable_batches {
            transport = transport.with_batches();
            if negotiate_batch_version {
                let mut facts = Extensions::new();
                facts.insert(WireVersion(ProtocolVersion::V2025_03_26));
                let _ = transport
                    .send_with(
                        JsonRpcMessage::Notification(JsonRpcNotification::new(
                            "notifications/initialized",
                            None,
                        )),
                        facts,
                    )
                    .await;
            }
        }

        let waker = futures::task::noop_waker();
        for _ in 0..4096 {
            if cancel_re_poll {
                // Poll once and immediately drop the future when pending to
                // exercise LineTransport's cancel-safety invariants mid-line.
                let poll_result = {
                    let mut fut = Box::pin(transport.recv());
                    let mut cx = Context::from_waker(&waker);
                    fut.as_mut().poll(&mut cx)
                };
                if let Poll::Ready(res) = poll_result {
                    match res {
                        Ok(Some(_)) => continue,
                        Ok(None) => break,
                        Err(e) => {
                            if is_fatal(e) {
                                break;
                            }
                            continue;
                        }
                    }
                }
            }
            match transport.recv().await {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    if is_fatal(e) {
                        break;
                    }
                }
            }
        }
    });
});
