//! Fused, zero-dependency WHATWG HTML §9.2.6 Server-Sent Events decoder with
//! integrated per-event byte budgeting.
//!
//! Handles arbitrary HTTP chunk boundaries (including 1-byte splits):
//! - single leading UTF-8 BOM stripping (counted toward the per-event cap)
//! - `\r\n`, `\r`, and `\n` line endings, including trailing lone `\r` at EOF
//! - lossy UTF-8 decoding (`U+FFFD` replacement instead of aborting the stream)
//! - strict ASCII-digits-only `retry:` parsing (rejecting `+1`, whitespace, etc.)
//! - NUL-byte guard on `id:`
//! - explicit `Option<String>` `last_event_id` that clears on empty `id:` / bare `id`
//! - immediate emission of data-less control blocks (`id:` / `retry:`) on blank lines

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// One decoded SSE block (either an event carrying `data:` or a data-less
/// control block that updated `id:` / `retry:`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SseEvent {
    /// Event type (`"message"` when unset).
    pub(super) event: String,
    /// Decoded `data:` payload, or `None` for a data-less control block.
    /// An empty `data:` line produces `Some(String::new())`.
    pub(super) data: Option<String>,
    /// Current stream `last event ID` after processing this block: `Some(id)`
    /// when non-empty, `None` when unset or explicitly cleared (`id:` / `id`).
    pub(super) id: Option<String>,
    /// Whether this block explicitly carried a valid `id:` field (including
    /// empty `id:` / bare `id`, which clears the cursor). Blocks without an
    /// `id:` field (such as a `retry:`-only polling event on a resumed stream)
    /// leave the caller's existing resume cursor intact.
    pub(super) id_set: bool,
    /// Reconnection delay if a valid `retry:` field appeared in this block.
    pub(super) retry: Option<Duration>,
}

/// Errors produced by [`SseStream`].
#[derive(Debug, thiserror::Error)]
pub(super) enum SseError {
    /// A single SSE event exceeded `max_response_bytes`.
    #[error("SSE event limit exceeded")]
    EventTooLarge,
    /// The underlying HTTP body stream failed.
    #[error("{0}")]
    Transport(#[source] std::io::Error),
}

impl SseError {
    /// Whether this failure represents a transport/connection drop worth
    /// attempting to resume with `Last-Event-ID`. Oversized events always fail
    /// the same way on replay and are never resumed.
    pub(super) fn is_connection_drop(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BomState {
    /// Number of leading UTF-8 BOM bytes matched so far (`0..=2`).
    Pending(usize),
    /// Leading BOM has been either stripped or ruled out.
    Done,
}

/// Push-based WHATWG §9.2.6 SSE decoder with fused per-event byte accounting.
#[derive(Debug)]
pub(super) struct SseDecoder {
    max_bytes: usize,
    event_bytes: usize,
    bom: BomState,
    prev_cr: bool,
    after_blank_cr: bool,
    line_buf: Vec<u8>,
    event_type: String,
    data_buf: String,
    has_data: bool,
    last_event_id: Option<String>,
    block_set_id: bool,
    pending_retry: Option<Duration>,
    block_has_control: bool,
    queue: VecDeque<SseEvent>,
    terminated: bool,
}

impl SseDecoder {
    /// Create a decoder enforcing `max_bytes` per SSE event block.
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            event_bytes: 0,
            bom: BomState::Pending(0),
            prev_cr: false,
            after_blank_cr: false,
            line_buf: Vec::new(),
            event_type: String::new(),
            data_buf: String::new(),
            has_data: false,
            last_event_id: None,
            block_set_id: false,
            pending_retry: None,
            block_has_control: false,
            queue: VecDeque::new(),
            terminated: false,
        }
    }

    /// Feed a chunk of raw bytes from the HTTP response stream.
    pub(super) fn feed(&mut self, chunk: &[u8]) -> Result<(), SseError> {
        if self.terminated {
            return Ok(());
        }
        for &b in chunk {
            if self.event_bytes >= self.max_bytes {
                self.terminated = true;
                return Err(SseError::EventTooLarge);
            }
            self.event_bytes += 1;

            match self.bom {
                BomState::Pending(n) => {
                    if b == UTF8_BOM[n] {
                        if n + 1 == UTF8_BOM.len() {
                            self.bom = BomState::Done;
                        } else {
                            self.bom = BomState::Pending(n + 1);
                        }
                        continue;
                    }
                    // Not a BOM: flush any previously buffered prefix bytes as
                    // ordinary line bytes, then handle `b`.
                    self.line_buf.extend_from_slice(&UTF8_BOM[..n]);
                    self.bom = BomState::Done;
                }
                BomState::Done => {}
            }

            self.process_byte(b);
        }
        Ok(())
    }

    /// Signal EOF on the byte stream.
    ///
    /// Per WHATWG §9.2.6, any trailing line not followed by a blank line is
    /// incomplete and discarded; any event terminated by a trailing lone `\r`
    /// was already dispatched immediately when `\r` was fed.
    pub(super) fn finish(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        // Flush any partial non-BOM bytes (still incomplete without a newline,
        // so nothing is dispatched).
        self.line_buf.clear();
        self.event_type.clear();
        self.data_buf.clear();
        self.has_data = false;
        self.pending_retry = None;
        self.block_set_id = false;
        self.block_has_control = false;
    }

    /// Pop the next decoded event or control block, if ready.
    pub(super) fn next_event(&mut self) -> Option<SseEvent> {
        self.queue.pop_front()
    }

    fn process_byte(&mut self, b: u8) {
        if b == b'\n' {
            if self.prev_cr {
                // Completes a `\r\n` whose line was already processed on `\r`.
                self.prev_cr = false;
                if self.after_blank_cr {
                    // The `\n` belongs to the blank line's `\r\n`, not the next event.
                    self.event_bytes = 0;
                    self.after_blank_cr = false;
                }
                return;
            }
            self.after_blank_cr = false;
            self.finish_line(false);
        } else if b == b'\r' {
            self.prev_cr = true;
            self.finish_line(true);
        } else {
            self.prev_cr = false;
            self.after_blank_cr = false;
            self.line_buf.push(b);
        }
    }

    fn finish_line(&mut self, from_cr: bool) {
        if self.line_buf.is_empty() {
            // Blank line: dispatch buffered event / control block and reset
            // per-event byte accounting.
            self.dispatch_block();
            self.event_bytes = 0;
            self.after_blank_cr = from_cr;
            return;
        }
        self.after_blank_cr = false;
        let line = String::from_utf8_lossy(&self.line_buf);
        // Comment lines begin with ':'.
        if !line.starts_with(':') {
            let (field, value) = match line.split_once(':') {
                Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
                None => (line.as_ref(), ""),
            };
            match field {
                "event" => {
                    self.event_type.clear();
                    self.event_type.push_str(value);
                }
                "data" => {
                    self.has_data = true;
                    self.data_buf.push_str(value);
                    self.data_buf.push('\n');
                }
                "id" => {
                    // WHATWG §9.2.6: ignore `id` field containing U+0000 NULL;
                    // otherwise update last event ID (empty clears it).
                    if !value.contains('\0') {
                        self.last_event_id = (!value.is_empty()).then(|| value.to_owned());
                        self.block_set_id = true;
                        self.block_has_control = true;
                    }
                }
                "retry" => {
                    // WHATWG §9.2.6: strictly ASCII digits only (reject `+1`,
                    // `-1`, whitespace, empty string, non-digits).
                    if !value.is_empty()
                        && value.bytes().all(|byte| byte.is_ascii_digit())
                        && let Ok(ms) = value.parse::<u64>()
                    {
                        self.pending_retry = Some(Duration::from_millis(ms));
                        self.block_has_control = true;
                    }
                }
                _ => {}
            }
        }
        self.line_buf.clear();
    }

    fn dispatch_block(&mut self) {
        let retry = self.pending_retry.take();
        let id_set = std::mem::take(&mut self.block_set_id);
        let has_control = std::mem::take(&mut self.block_has_control);
        let has_data = std::mem::take(&mut self.has_data);
        let event_type = std::mem::take(&mut self.event_type);

        if has_data {
            let mut data = std::mem::take(&mut self.data_buf);
            if data.ends_with('\n') {
                data.pop();
            }
            let event = if event_type.is_empty() {
                "message".to_owned()
            } else {
                event_type
            };
            self.queue.push_back(SseEvent {
                event,
                data: Some(data),
                id: self.last_event_id.clone(),
                id_set,
                retry,
            });
        } else {
            self.data_buf.clear();
            if has_control {
                self.queue.push_back(SseEvent {
                    event: String::new(),
                    data: None,
                    id: self.last_event_id.clone(),
                    id_set,
                    retry,
                });
            }
        }
    }
}

/// Async stream adapter turning raw HTTP body chunks into decoded [`SseEvent`]s.
pub(super) struct SseStream<S> {
    inner: S,
    decoder: SseDecoder,
    done: bool,
}

impl<S> SseStream<S> {
    /// Wrap a byte-chunk stream with per-event byte cap `max_bytes`.
    pub(super) fn new(inner: S, max_bytes: usize) -> Self {
        Self {
            inner,
            decoder: SseDecoder::new(max_bytes),
            done: false,
        }
    }
}

/// Boxed HTTP response byte-chunk stream fed into [`SseStream`].
pub(super) type ResponseByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// Build an [`SseStream`] over a `reqwest::Response`.
pub(super) fn sse_from_response(
    response: reqwest::Response,
    max_bytes: usize,
) -> SseStream<ResponseByteStream> {
    let bytes = response
        .bytes_stream()
        .map(|chunk| chunk.map_err(|e| std::io::Error::other(e.without_url())));
    SseStream::new(Box::pin(bytes), max_bytes)
}

impl<S> Stream for SseStream<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Unpin,
{
    type Item = Result<SseEvent, SseError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(event) = this.decoder.next_event() {
                return Poll::Ready(Some(Ok(event)));
            }
            if this.done {
                return Poll::Ready(None);
            }
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.done = true;
                    this.decoder.finish();
                    return Poll::Ready(this.decoder.next_event().map(Ok));
                }
                Poll::Ready(Some(Err(io))) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(SseError::Transport(io))));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if let Err(err) = this.decoder.feed(&chunk) {
                        this.done = true;
                        return Poll::Ready(Some(Err(err)));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn collect_events(
        chunks: Vec<&[u8]>,
        max_bytes: usize,
    ) -> Result<Vec<SseEvent>, SseError> {
        let stream = futures::stream::iter(
            chunks
                .into_iter()
                .map(|c| Ok::<_, std::io::Error>(Bytes::copy_from_slice(c))),
        );
        let mut sse = SseStream::new(stream, max_bytes);
        let mut out = Vec::new();
        while let Some(item) = sse.next().await {
            out.push(item?);
        }
        Ok(out)
    }

    async fn collect_all_splits(input: &[u8], max_bytes: usize) -> Vec<SseEvent> {
        let whole = collect_events(vec![input], max_bytes).await.unwrap();
        // Every single split point with an empty chunk inserted in between.
        for split in 0..=input.len() {
            let got = collect_events(vec![&input[..split], b"", &input[split..]], max_bytes)
                .await
                .unwrap();
            assert_eq!(got, whole, "mismatch at split {split}");
        }
        // Byte-by-byte delivery.
        let one_by_one: Vec<&[u8]> = input.chunks(1).collect();
        let got = collect_events(one_by_one, max_bytes).await.unwrap();
        assert_eq!(got, whole, "mismatch at 1-byte chunks");
        whole
    }

    #[tokio::test]
    async fn bom_is_stripped_once_across_splits_and_counts_toward_limit() {
        let input = b"\xef\xbb\xbfdata: first\n\ndata: second\n\n";
        let events = collect_all_splits(input, 16).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data.as_deref(), Some("first"));
        assert_eq!(events[1].data.as_deref(), Some("second"));

        // 15 bytes is one byte short of the 16-byte first event (BOM included).
        let err = collect_events(input.chunks(1).collect(), 15)
            .await
            .unwrap_err();
        assert!(matches!(err, SseError::EventTooLarge));
        assert!(!err.is_connection_drop());

        // Only a single leading BOM is stripped; a second BOM stays as data/field.
        let double_bom = b"\xef\xbb\xbf\xef\xbb\xbfdata: ignored\n\ndata: ok\n\n";
        let events = collect_all_splits(double_bom, 1024).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn cr_crlf_lf_and_trailing_lone_cr_at_eof_all_dispatch() {
        // Pure CR endings ending with a trailing lone `\r` at EOF:
        // `eventsource-stream2` dropped the final event here.
        let cr_only = b"data: one\r\rdata: two\r\r";
        let events = collect_all_splits(cr_only, 1024).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data.as_deref(), Some("one"));
        assert_eq!(events[1].data.as_deref(), Some("two"));

        // Mixed CRLF + LF + trailing lone CR.
        let mixed = b"data: a\r\n\r\ndata: b\n\ndata: c\r\n\r";
        let events = collect_all_splits(mixed, 1024).await;
        assert_eq!(
            events.iter().map(|e| e.data.as_deref()).collect::<Vec<_>>(),
            vec![Some("a"), Some("b"), Some("c")]
        );

        // Incomplete trailing event with no blank line is discarded at EOF.
        let incomplete = b"data: ok\n\ndata: truncated\n";
        let events = collect_all_splits(incomplete, 1024).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn invalid_utf8_uses_replacement_char_instead_of_aborting() {
        // Valid multibyte UTF-8 (é = 0xC3 0xA9, 🚀 = 0xF0 0x9F 0x9A 0x80)
        // plus invalid bytes (0xFF, truncated 0xE2 0x82) split across chunks.
        let input = b"data: caf\xc3\xa9 \xff \xe2\x82 \xf0\x9f\x9a\x80\n\ndata: after\n\n";
        let events = collect_all_splits(input, 1024).await;
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].data.as_deref(),
            Some("caf\u{00e9} \u{fffd} \u{fffd} \u{1f680}")
        );
        assert_eq!(events[1].data.as_deref(), Some("after"));
    }

    #[tokio::test]
    async fn retry_requires_strict_ascii_digits_only() {
        let input = concat!(
            "retry: +1\ndata: plus\n\n",
            "retry: -5\ndata: minus\n\n",
            "retry: 100ms\ndata: suffix\n\n",
            "retry:  250\ndata: extra-space\n\n",
            "retry: 250 \ndata: trailing-space\n\n",
            "retry:\ndata: empty\n\n",
            "retry: 1500\ndata: valid\n\n",
        )
        .as_bytes();
        let events = collect_all_splits(input, 1024).await;
        assert_eq!(events.len(), 7);
        for ev in &events[..6] {
            assert_eq!(ev.retry, None, "expected None retry for {:?}", ev.data);
        }
        assert_eq!(events[6].retry, Some(Duration::from_millis(1500)));
    }

    #[tokio::test]
    async fn id_persists_clears_on_empty_or_bare_and_ignores_nul() {
        let input = concat!(
            "id: 17\ndata: first\n\n",
            "data: carries-forward\n\n",
            "id: bad\0id\ndata: nul-ignored\n\n",
            "id:\ndata: cleared-empty\n\n",
            "id: 99\ndata: set-again\n\n",
            "id\ndata: cleared-bare\n\n",
        )
        .as_bytes();
        let events = collect_all_splits(input, 1024).await;
        assert_eq!(
            events.iter().map(|e| e.id.as_deref()).collect::<Vec<_>>(),
            vec![Some("17"), Some("17"), Some("17"), None, Some("99"), None,]
        );
    }

    #[tokio::test]
    async fn dataless_control_blocks_emit_id_and_retry_immediately() {
        let input = concat!(
            "id: 42\nretry: 3000\n\n",
            "id:\n\n",
            ": keep-alive comment\n\n",
            "event: custom\n\n",
            "data: after\n\n",
        )
        .as_bytes();
        let events = collect_all_splits(input, 1024).await;
        assert_eq!(events.len(), 3);
        // 1. Control block setting id + retry without data.
        assert_eq!(events[0].data, None);
        assert_eq!(events[0].id.as_deref(), Some("42"));
        assert_eq!(events[0].retry, Some(Duration::from_millis(3000)));
        // 2. Control block clearing id without data.
        assert_eq!(events[1].data, None);
        assert_eq!(events[1].id, None);
        assert_eq!(events[1].retry, None);
        // 3. Comment and orphan `event: custom` produced no events and reset
        // `event_type` back to default `"message"`.
        assert_eq!(events[2].event, "message");
        assert_eq!(events[2].data.as_deref(), Some("after"));
        assert_eq!(events[2].id, None);
    }

    #[tokio::test]
    async fn multiline_data_and_single_leading_space_stripping() {
        let input = b"data: line1\ndata:  line2\ndata:\tdata3\ndata\n\n";
        let events = collect_all_splits(input, 1024).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.as_deref(), Some("line1\n line2\n\tdata3\n"));
    }

    #[tokio::test]
    async fn crlf_event_boundary_does_not_leak_byte_into_next_event() {
        // Each event is 11 bytes (`data: a\r\n\r\n`); second event must fit
        // under `max_bytes = 11` without carrying the first event's final `\n`.
        let input = b"data: a\r\n\r\ndata: b\r\n\r\n";
        let events = collect_all_splits(input, 11).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data.as_deref(), Some("a"));
        assert_eq!(events[1].data.as_deref(), Some("b"));
    }
}
