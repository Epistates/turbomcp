//! The STDIO transport: newline-delimited JSON frames over a process's stdin
//! (inbound) and stdout (outbound) — the transport Claude Desktop and most local
//! MCP launchers speak. Framing (split on `\n`) is this module's job; turning a
//! frame's bytes into a value is the [`Codec`]'s.
//!
//! The framing lives in [`LineTransport`], generic over any async byte streams,
//! so it is unit-testable over an in-memory pipe. [`StdioTransport`]/[`stdio`]
//! specialize it to stdin/stdout. A server serves it with
//! `server.serve(stdio())`, which wires the session adapter and closes listen
//! streams at shutdown; a transport author drives a bare service with
//! [`serve_with`](crate::serve_with)`(stdio(), service, config)`.

use std::io::IoSlice;

use futures::FutureExt as _;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Stdout};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::io::StreamReader;
use turbomcp_core::codec::{Bytes, Codec, CodecError, DefaultCodec, batch_spans, decode_message};
use turbomcp_core::{Extensions, InvalidFrame, JsonRpcMessage, ProtocolVersion, RequestId};

use crate::Transport;

/// Failures from the line transport.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StdioError {
    /// An I/O error on the underlying stream.
    #[error("stdio i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// A frame could not be encoded.
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),
    /// One inbound line wasn't a valid message. Recoverable: the next line is
    /// the next frame.
    #[error("invalid frame: {0}")]
    InvalidFrame(InvalidFrame),
    /// A single inbound line exceeded [`LineTransport`]'s configured maximum.
    /// Recoverable: the rest of the line is discarded unread, never buffered,
    /// and reading resumes after its newline.
    #[error("inbound line exceeded the {max}-byte maximum")]
    LineTooLong {
        /// The configured per-line cap, in bytes.
        max: usize,
    },
}

/// Default cap on one inbound line (a single JSON-RPC frame), in bytes.
///
/// A line longer than this is refused with [`StdioError::LineTooLong`] and
/// skipped rather than growing the read buffer without bound, so a peer that
/// streams bytes and never sends `\n` can't force an unbounded allocation. 64 MiB clears any realistic MCP frame (including base64
/// image/audio payloads) while bounding the worst case; tune with
/// [`LineTransport::with_max_line_bytes`].
pub const DEFAULT_MAX_LINE_BYTES: usize = 64 * 1024 * 1024;

/// How many encoded frames may wait for the writer before
/// [`send`](Transport::send) waits too.
const WRITE_QUEUE_FRAMES: usize = 64;

/// Newline-delimited JSON-RPC over any async reader/writer pair.
///
/// Each inbound line is one complete frame (blank lines are skipped); each
/// outbound frame is written followed by `\n`. Stdio is the
/// `R = BufReader<Stdin>`, `W = Stdout` specialization ([`StdioTransport`]).
///
/// Writes happen on a task of their own, started by the first `send`, so a
/// frame bigger than the pipe buffer never stops this side reading. When both
/// peers wrote inline, each could block writing a large frame to a peer that
/// was itself blocked writing, and neither drained its input. `send` queues up
/// to a bounded number of frames and then waits, which is the backpressure;
/// [`close`](Transport::close) writes out whatever is queued.
///
/// Inbound lines are bounded by [`DEFAULT_MAX_LINE_BYTES`] (override with
/// [`with_max_line_bytes`](Self::with_max_line_bytes)) so a peer cannot exhaust
/// memory with an endless unterminated line.
pub struct LineTransport<R, W, C = DefaultCodec> {
    reader: R,
    writer: Writer<W>,
    codec: C,
    buf: Vec<u8>,
    max_line_bytes: usize,
    write_timeout: Option<std::time::Duration>,
    /// State while discarding an overlong line up to its `\n`. Kept as a field
    /// so a `recv` future dropped mid-skip resumes cleanly.
    discarding: DiscardState,
    /// Whether a line holding a JSON-RPC batch is taken apart
    /// ([`with_batches`](LineTransport::with_batches)).
    batches: bool,
    batch_version: Option<ProtocolVersion>,
    /// Offsets in `buf`. Decode only the member requested by this recv.
    batched: std::vec::IntoIter<std::ops::Range<usize>>,
}

impl<R, W, C> core::fmt::Debug for LineTransport<R, W, C> {
    /// Deliberately unbounded in `R`/`W`/`C`: a derive would demand `Debug` of
    /// whichever byte streams the user plugged in, so a struct holding a
    /// transport could not derive its own.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LineTransport")
            .field("max_line_bytes", &self.max_line_bytes)
            .field("buffered", &self.buf.len())
            .finish_non_exhaustive()
    }
}

/// A task's `JoinHandle` that aborts the task when dropped, unless the task
/// already ended. Awaiting it waits for the task; if that wait is itself
/// cancelled (a drain deadline dropping `close`), the guard is dropped with it
/// and the task is aborted, so a `LineTransport` never leaves a detached
/// writer behind.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }
}

impl<T> std::future::Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let handle = self.0.as_mut().expect("polled after completion");
        let out = std::task::ready!(std::pin::Pin::new(handle).poll(cx));
        self.0 = None;
        std::task::Poll::Ready(out)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// The outbound half: the byte stream until the first `send`, then the queue
/// in front of the task that owns it.
enum Writer<W> {
    Idle(W),
    Running {
        queue: mpsc::Sender<Bytes>,
        task: AbortOnDrop<std::io::Result<()>>,
    },
    /// The task has ended and its error was reported.
    Stopped,
}

impl<W: AsyncWrite + Unpin + Send + 'static> Writer<W> {
    /// The queue to the writer task, starting the task on first use. Started
    /// lazily so a transport can be built before a runtime exists.
    fn queue(
        &mut self,
        write_timeout: Option<std::time::Duration>,
    ) -> Result<&mpsc::Sender<Bytes>, StdioError> {
        if matches!(self, Self::Idle(_)) {
            let Self::Idle(writer) = std::mem::replace(self, Self::Stopped) else {
                unreachable!()
            };
            let (queue, frames) = mpsc::channel(WRITE_QUEUE_FRAMES);
            let task = AbortOnDrop::new(tokio::spawn(write_frames(writer, frames, write_timeout)));
            *self = Self::Running { queue, task };
        }
        match self {
            Self::Running { queue, .. } => Ok(queue),
            _ => Err(writer_stopped()),
        }
    }

    /// Why the writer task ended, once it has.
    async fn failure(&mut self) -> StdioError {
        match std::mem::replace(self, Self::Stopped) {
            Self::Running { queue, task } => {
                drop(queue);
                match task.await {
                    Ok(Err(e)) => StdioError::Io(e),
                    Ok(Ok(())) => writer_stopped(),
                    Err(join) => StdioError::Io(std::io::Error::other(join)),
                }
            }
            _ => writer_stopped(),
        }
    }
}

fn writer_stopped() -> StdioError {
    StdioError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "the line writer has stopped",
    ))
}

async fn write_with_timeout<F>(timeout: Option<std::time::Duration>, fut: F) -> std::io::Result<()>
where
    F: core::future::Future<Output = std::io::Result<()>>,
{
    let Some(limit) = timeout else {
        return fut.await;
    };
    tokio::pin!(fut);
    if let Some(res) = fut.as_mut().now_or_never() {
        return res;
    }
    tokio::time::timeout(limit, fut).await.map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "line transport write timed out",
        )
    })?
}

/// Maximum number of queued newline-terminated frames flushed together in a
/// single vectored write batch.
const MAX_WRITE_BATCH_FRAMES: usize = 32;

/// Write all bytes across `frames` using `AsyncWriteExt::write_vectored`
/// without copying them into an intermediate buffer.
async fn write_all_vectored<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frames: &[Bytes],
) -> std::io::Result<()> {
    let mut idx = 0usize;
    let mut offset = 0usize;
    while idx < frames.len() {
        let mut slices = [IoSlice::new(&[]); MAX_WRITE_BATCH_FRAMES];
        let mut count = 0usize;
        for (i, frame) in frames[idx..].iter().enumerate() {
            let slice = if i == 0 { &frame[offset..] } else { &frame[..] };
            if !slice.is_empty() {
                slices[count] = IoSlice::new(slice);
                count += 1;
            }
        }
        if count == 0 {
            break;
        }
        let mut written = writer.write_vectored(&slices[..count]).await?;
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole vectored batch",
            ));
        }
        while written > 0 && idx < frames.len() {
            let rem = frames[idx].len() - offset;
            if written >= rem {
                written -= rem;
                idx += 1;
                offset = 0;
            } else {
                offset += written;
                written = 0;
            }
        }
    }
    Ok(())
}

/// Append the line delimiter `\n` to an encoded frame in place whenever the
/// underlying `Bytes` buffer is uniquely owned (avoiding a second copy in the
/// writer task).
fn append_newline(frame: Bytes) -> Bytes {
    match frame.try_into_mut() {
        Ok(mut buf) => {
            buf.extend_from_slice(b"\n");
            buf.freeze()
        }
        Err(frame) => {
            let mut buf = Vec::with_capacity(frame.len() + 1);
            buf.extend_from_slice(&frame);
            buf.push(b'\n');
            Bytes::from(buf)
        }
    }
}

/// Write queued newline-terminated frames until the queue closes. Single frames
/// write straight out of their `Bytes` buffer with zero copies; multi-frame
/// batches use `write_vectored` when the writer supports vectored I/O (or
/// coalesce into a bounded scratch buffer otherwise) before flushing when the
/// queue runs dry.
async fn write_frames<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut frames: mpsc::Receiver<Bytes>,
    write_timeout: Option<std::time::Duration>,
) -> std::io::Result<()> {
    const BATCH_LIMIT: usize = 64 * 1024;
    let vectored = writer.is_write_vectored();
    let mut batch: Vec<Bytes> = Vec::with_capacity(MAX_WRITE_BATCH_FRAMES);
    let mut scratch = Vec::new();
    while let Some(frame) = frames.recv().await {
        let mut total = frame.len();
        batch.push(frame);
        while total < BATCH_LIMIT && batch.len() < MAX_WRITE_BATCH_FRAMES {
            match frames.try_recv() {
                Ok(next) => {
                    total += next.len();
                    batch.push(next);
                }
                Err(_) => break,
            }
        }
        if batch.len() == 1 {
            write_with_timeout(write_timeout, writer.write_all(&batch[0])).await?;
        } else if vectored {
            write_with_timeout(write_timeout, write_all_vectored(&mut writer, &batch)).await?;
        } else {
            scratch.reserve(total);
            for frame in &batch {
                scratch.extend_from_slice(frame);
            }
            write_with_timeout(write_timeout, writer.write_all(&scratch)).await?;
            scratch.clear();
            if scratch.capacity() > BATCH_LIMIT {
                scratch.shrink_to(BATCH_LIMIT);
            }
        }
        batch.clear();
        if frames.is_empty() {
            write_with_timeout(write_timeout, writer.flush()).await?;
        }
    }
    write_with_timeout(write_timeout, writer.flush()).await
}

impl<R, W, C: Codec> LineTransport<R, W, C> {
    /// Build a transport over `reader`/`writer` with the given codec and the
    /// default per-line cap ([`DEFAULT_MAX_LINE_BYTES`]).
    pub fn new(reader: R, writer: W, codec: C) -> Self {
        Self {
            reader,
            writer: Writer::Idle(writer),
            codec,
            buf: Vec::new(),
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            write_timeout: None,
            discarding: DiscardState::None,
            batches: false,
            batch_version: None,
            batched: Default::default(),
        }
    }

    /// Take a line holding a JSON-RPC batch apart and receive its members one
    /// at a time, for a client talking to a `2025-03-26` server: that
    /// revision's clients "MUST support receiving JSON-RPC batches". Off by
    /// default, so a server refuses a batch as every later revision says to.
    /// The client's `notifications/initialized` carries [`crate::WireVersion`]
    /// via [`Transport::send_with`]. Before that signal and on other revisions,
    /// arrays count as one invalid frame. Each accepted batch is limited to
    /// [`turbomcp_core::codec::MAX_BATCH_MEMBERS`] members. Replies to its
    /// requests go back one by one.
    #[must_use]
    pub fn with_batches(mut self) -> Self {
        self.batches = true;
        self
    }

    fn clear_line(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > 64 * 1024 {
            self.buf.shrink_to(64 * 1024);
        }
    }

    /// Cap a single inbound line at `max` bytes; a longer line is refused with
    /// [`StdioError::LineTooLong`] and skipped. Lower this when serving
    /// untrusted peers with small expected frames; raise it for large trusted
    /// payloads. `0` is treated as `1` (a cap of at least one byte).
    #[must_use]
    pub fn with_max_line_bytes(mut self, max: usize) -> Self {
        self.max_line_bytes = max.max(1);
        self
    }

    /// Bound each outbound write/flush on the underlying writer task. When a
    /// peer stops reading and the pipe stalls past `timeout`, the writer task
    /// terminates with [`std::io::ErrorKind::TimedOut`] instead of hanging.
    #[must_use]
    pub fn with_write_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.write_timeout = timeout;
        self
    }
}

impl<R, W, C> LineTransport<R, W, C>
where
    R: AsyncBufRead + Unpin,
{
    /// Discard remaining bytes of an oversized line up to `\n` (or EOF) while
    /// streaming them through the active [`OversizedResponseScanner`].
    async fn finish_discarding_scan(&mut self) -> Result<StdioError, std::io::Error> {
        loop {
            if let DiscardState::Scanning(scanner) = &self.discarding
                && scanner.cannot_be_response()
            {
                self.discarding = DiscardState::SkipOnly;
                return Ok(StdioError::LineTooLong {
                    max: self.max_line_bytes,
                });
            }
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                let DiscardState::Scanning(scanner) =
                    std::mem::replace(&mut self.discarding, DiscardState::None)
                else {
                    unreachable!()
                };
                return Ok(oversized_error(*scanner, self.max_line_bytes));
            }
            let (chunk_end, consume, done) = match available.iter().position(|&b| b == b'\n') {
                Some(i) => (i, i + 1, true),
                None => (available.len(), available.len(), false),
            };
            if let DiscardState::Scanning(scanner) = &mut self.discarding {
                scanner.feed(&available[..chunk_end]);
            }
            self.reader.consume(consume);
            if done {
                let DiscardState::Scanning(scanner) =
                    std::mem::replace(&mut self.discarding, DiscardState::None)
                else {
                    unreachable!()
                };
                return Ok(oversized_error(*scanner, self.max_line_bytes));
            }
        }
    }
}

/// State while skipping past an inbound line that exceeded `max_line_bytes`.
enum DiscardState {
    None,
    /// Skip unread bytes to the next `\n` without inspecting them.
    SkipOnly,
    /// Stream discarded bytes through a constant-memory top-level JSON `"id"`
    /// scanner so an oversized JSON-RPC response correlates back to its waiting
    /// caller immediately instead of timing out.
    Scanning(Box<OversizedResponseScanner>),
}

/// Maximum byte length buffered for a single top-level JSON key while scanning
/// an oversized line (long enough for escaped `"method"`/`"result"`/`"error"`/`"id"`).
const MAX_SCAN_KEY_BYTES: usize = 32;

/// Maximum byte length buffered for a top-level `"id"` value while scanning an
/// oversized response line.
const MAX_SCAN_ID_BYTES: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CurrentKey {
    Id,
    Other,
}

#[derive(Clone, Copy)]
enum ScanState {
    Bom(u8),
    BeforeRoot,
    ExpectKeyOrEnd,
    ExpectKey,
    InKey {
        escaped: bool,
    },
    ExpectColon,
    ExpectValue,
    CaptureIdString {
        escaped: bool,
    },
    CaptureIdNumber,
    SkipString {
        escaped: bool,
    },
    SkipComposite {
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    SkipPrimitive,
    ExpectCommaOrEnd,
    AfterRoot,
    Failed,
}

/// Constant-memory streaming JSON top-level `"id"` / response classifier for
/// lines that exceed `max_line_bytes`.
///
/// Tracks only depth-1 envelope keys (`"id"`, `"method"`, `"result"`,
/// `"error"`), skipping nested objects/arrays/strings with an integer depth
/// counter and fixed-cap scratch buffers so memory stays O(1) even on a
/// multi-gigabyte line.
struct OversizedResponseScanner {
    state: ScanState,
    key_buf: [u8; MAX_SCAN_KEY_BYTES],
    key_len: usize,
    key_overflow: bool,
    key_has_escape: bool,
    current_key: CurrentKey,
    id_buf: Vec<u8>,
    id_overflow: bool,
    id: Option<RequestId>,
    id_count: u8,
    has_method: bool,
    has_result_or_error: bool,
}

impl OversizedResponseScanner {
    fn new() -> Self {
        Self {
            state: ScanState::Bom(0),
            key_buf: [0; MAX_SCAN_KEY_BYTES],
            key_len: 0,
            key_overflow: false,
            key_has_escape: false,
            current_key: CurrentKey::Other,
            id_buf: Vec::new(),
            id_overflow: false,
            id: None,
            id_count: 0,
            has_method: false,
            has_result_or_error: false,
        }
    }

    /// True once the line can no longer yield a correlated JSON-RPC response
    /// (non-JSON flood, `"method"` present, or duplicate `"id"`).
    fn cannot_be_response(&self) -> bool {
        matches!(self.state, ScanState::Failed) || self.has_method || self.id_count > 1
    }

    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if matches!(self.state, ScanState::Failed) {
                return;
            }
            self.step(b);
        }
    }

    fn step(&mut self, b: u8) {
        match self.state {
            ScanState::Bom(0) => {
                if b == 0xEF {
                    self.state = ScanState::Bom(1);
                } else {
                    self.state = ScanState::BeforeRoot;
                    self.step(b);
                }
            }
            ScanState::Bom(1) => {
                self.state = if b == 0xBB {
                    ScanState::Bom(2)
                } else {
                    ScanState::Failed
                };
            }
            ScanState::Bom(_) => {
                self.state = if b == 0xBF {
                    ScanState::BeforeRoot
                } else {
                    ScanState::Failed
                };
            }
            ScanState::BeforeRoot => {
                if is_json_ws(b) {
                    return;
                }
                self.state = if b == b'{' {
                    ScanState::ExpectKeyOrEnd
                } else {
                    ScanState::Failed
                };
            }
            ScanState::ExpectKeyOrEnd => {
                if is_json_ws(b) {
                    return;
                }
                match b {
                    b'}' => self.state = ScanState::AfterRoot,
                    b'"' => self.begin_key(),
                    _ => self.state = ScanState::Failed,
                }
            }
            ScanState::ExpectKey => {
                if is_json_ws(b) {
                    return;
                }
                match b {
                    b'"' => self.begin_key(),
                    _ => self.state = ScanState::Failed,
                }
            }
            ScanState::InKey { escaped } => {
                if escaped {
                    self.push_key_byte(b);
                    self.state = ScanState::InKey { escaped: false };
                } else if b == b'\\' {
                    self.key_has_escape = true;
                    self.push_key_byte(b);
                    self.state = ScanState::InKey { escaped: true };
                } else if b == b'"' {
                    self.push_key_byte(b);
                    self.finish_key();
                    self.state = ScanState::ExpectColon;
                } else if b < 0x20 {
                    self.state = ScanState::Failed;
                } else {
                    self.push_key_byte(b);
                }
            }
            ScanState::ExpectColon => {
                if is_json_ws(b) {
                    return;
                }
                self.state = if b == b':' {
                    ScanState::ExpectValue
                } else {
                    ScanState::Failed
                };
            }
            ScanState::ExpectValue => {
                if is_json_ws(b) {
                    return;
                }
                let capture_id = self.current_key == CurrentKey::Id && self.id_count == 1;
                match b {
                    b'"' => {
                        if capture_id {
                            self.id_buf.clear();
                            self.id_buf.push(b'"');
                            self.id_overflow = false;
                            self.state = ScanState::CaptureIdString { escaped: false };
                        } else {
                            self.state = ScanState::SkipString { escaped: false };
                        }
                    }
                    b'{' | b'[' => {
                        self.state = ScanState::SkipComposite {
                            depth: 1,
                            in_string: false,
                            escaped: false,
                        };
                    }
                    b'-' | b'0'..=b'9' if capture_id => {
                        self.id_buf.clear();
                        self.id_buf.push(b);
                        self.id_overflow = false;
                        self.state = ScanState::CaptureIdNumber;
                    }
                    b if is_primitive_byte(b) => {
                        self.state = ScanState::SkipPrimitive;
                    }
                    _ => self.state = ScanState::Failed,
                }
            }
            ScanState::CaptureIdString { escaped } => {
                if escaped {
                    self.push_id_byte(b);
                    self.state = ScanState::CaptureIdString { escaped: false };
                } else if b == b'\\' {
                    self.push_id_byte(b);
                    self.state = ScanState::CaptureIdString { escaped: true };
                } else if b == b'"' {
                    self.push_id_byte(b);
                    if !self.id_overflow
                        && let Ok(s) = serde_json::from_slice::<String>(&self.id_buf)
                    {
                        self.id = Some(RequestId::String(s));
                    }
                    self.id_buf.clear();
                    self.state = ScanState::ExpectCommaOrEnd;
                } else if b < 0x20 {
                    self.state = ScanState::Failed;
                } else {
                    self.push_id_byte(b);
                }
            }
            ScanState::CaptureIdNumber => {
                if is_json_ws(b) || b == b',' || b == b'}' {
                    if !self.id_overflow
                        && let Ok(id) = serde_json::from_slice::<RequestId>(&self.id_buf)
                    {
                        self.id = Some(id);
                    }
                    self.id_buf.clear();
                    self.state = match b {
                        b',' => ScanState::ExpectKey,
                        b'}' => ScanState::AfterRoot,
                        _ => ScanState::ExpectCommaOrEnd,
                    };
                } else if is_primitive_byte(b) {
                    self.push_id_byte(b);
                } else {
                    self.state = ScanState::Failed;
                }
            }
            ScanState::SkipString { escaped } => {
                if escaped {
                    self.state = ScanState::SkipString { escaped: false };
                } else if b == b'\\' {
                    self.state = ScanState::SkipString { escaped: true };
                } else if b == b'"' {
                    self.state = ScanState::ExpectCommaOrEnd;
                } else if b < 0x20 {
                    self.state = ScanState::Failed;
                }
            }
            ScanState::SkipComposite {
                mut depth,
                mut in_string,
                mut escaped,
            } => {
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_string = false;
                    } else if b < 0x20 {
                        self.state = ScanState::Failed;
                        return;
                    }
                } else {
                    match b {
                        b'"' => in_string = true,
                        b'{' | b'[' => depth = depth.saturating_add(1),
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                self.state = ScanState::ExpectCommaOrEnd;
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                self.state = ScanState::SkipComposite {
                    depth,
                    in_string,
                    escaped,
                };
            }
            ScanState::SkipPrimitive => {
                if is_json_ws(b) {
                    self.state = ScanState::ExpectCommaOrEnd;
                } else if b == b',' {
                    self.state = ScanState::ExpectKey;
                } else if b == b'}' {
                    self.state = ScanState::AfterRoot;
                } else if !is_primitive_byte(b) {
                    self.state = ScanState::Failed;
                }
            }
            ScanState::ExpectCommaOrEnd => {
                if is_json_ws(b) {
                    return;
                }
                match b {
                    b',' => self.state = ScanState::ExpectKey,
                    b'}' => self.state = ScanState::AfterRoot,
                    _ => self.state = ScanState::Failed,
                }
            }
            ScanState::AfterRoot => {
                if !is_json_ws(b) {
                    self.state = ScanState::Failed;
                }
            }
            ScanState::Failed => {}
        }
    }

    fn begin_key(&mut self) {
        self.key_len = 0;
        self.key_overflow = false;
        self.key_has_escape = false;
        self.push_key_byte(b'"');
        self.state = ScanState::InKey { escaped: false };
    }

    fn push_key_byte(&mut self, b: u8) {
        if self.key_len < MAX_SCAN_KEY_BYTES {
            self.key_buf[self.key_len] = b;
            self.key_len += 1;
        } else {
            self.key_overflow = true;
        }
    }

    fn push_id_byte(&mut self, b: u8) {
        if self.id_buf.len() < MAX_SCAN_ID_BYTES {
            self.id_buf.push(b);
        } else {
            self.id_overflow = true;
        }
    }

    fn finish_key(&mut self) {
        self.current_key = CurrentKey::Other;
        if self.key_overflow || self.key_len < 2 {
            return;
        }
        let decoded: std::borrow::Cow<'_, str> = if !self.key_has_escape {
            let Ok(s) = std::str::from_utf8(&self.key_buf[1..self.key_len - 1]) else {
                return;
            };
            std::borrow::Cow::Borrowed(s)
        } else {
            let Ok(s) = serde_json::from_slice::<String>(&self.key_buf[..self.key_len]) else {
                return;
            };
            std::borrow::Cow::Owned(s)
        };
        match decoded.as_ref() {
            "id" => {
                self.id_count = self.id_count.saturating_add(1);
                if self.id_count > 1 {
                    self.id = None;
                } else {
                    self.current_key = CurrentKey::Id;
                }
            }
            "method" => self.has_method = true,
            "result" | "error" => self.has_result_or_error = true,
            _ => {}
        }
    }

    fn finish_response_id(self) -> Option<RequestId> {
        if matches!(self.state, ScanState::AfterRoot)
            && !self.has_method
            && self.has_result_or_error
            && self.id_count == 1
        {
            self.id
        } else {
            None
        }
    }
}

const fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

const fn is_primitive_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

fn oversized_error(scanner: OversizedResponseScanner, max: usize) -> StdioError {
    if let Some(id) = scanner.finish_response_id() {
        return StdioError::InvalidFrame(InvalidFrame {
            id: Some(id),
            is_response: true,
            code: turbomcp_core::codes::INVALID_REQUEST,
            message: format!("Invalid Request: frame exceeds {max} bytes"),
        });
    }
    StdioError::LineTooLong { max }
}

/// Outcome of one bounded line read.
enum LineRead {
    /// A line was read into the buffer (its trailing `\n`, if any, included).
    Line,
    /// Clean end-of-stream with nothing buffered.
    Eof,
    /// The line would exceed the cap; reading stopped.
    TooLong,
}

/// Consume bytes up to and including the next `\n` without keeping them.
/// `Ok(true)` once the newline is found, `Ok(false)` at end of stream.
async fn skip_line<R>(reader: &mut R) -> Result<bool, std::io::Error>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(false);
        }
        match available.iter().position(|&b| b == b'\n') {
            Some(i) => {
                reader.consume(i + 1);
                return Ok(true);
            }
            None => {
                let n = available.len();
                reader.consume(n);
            }
        }
    }
}

/// Read one `\n`-terminated line into `buf`, never letting `buf` grow past
/// `max` bytes. Unlike [`AsyncBufReadExt::read_line`], an unterminated flood is
/// bounded: once the accumulated bytes would exceed `max` we stop and report
/// [`LineRead::TooLong`] instead of allocating without limit.
async fn read_line_capped<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> Result<LineRead, std::io::Error>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            // EOF: a final line without a trailing newline still counts.
            return Ok(if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        let (payload_take, consume_take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (i, i + 1, true), // exclude the trailing '\n' from payload length
            None => (available.len(), available.len(), false),
        };
        if payload_take > max.saturating_sub(buf.len()) {
            return Ok(LineRead::TooLong); // don't consume; the caller aborts
        }
        buf.extend_from_slice(&available[..payload_take]);
        reader.consume(consume_take);
        if done {
            return Ok(LineRead::Line);
        }
    }
}

impl<R, W, C> Transport for LineTransport<R, W, C>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    C: Codec,
{
    type Error = StdioError;

    fn capabilities(&self) -> crate::TransportCapabilities {
        crate::TransportCapabilities::new().with_network(crate::NetworkFacts::pipe())
    }

    fn invalid_frame(error: Self::Error) -> Result<InvalidFrame, Self::Error> {
        match error {
            StdioError::InvalidFrame(frame) => Ok(frame),
            StdioError::LineTooLong { max } => Ok(InvalidFrame::too_large(max)),
            other => Err(other),
        }
    }

    async fn send_with(
        &mut self,
        msg: JsonRpcMessage,
        facts: Extensions,
    ) -> Result<(), Self::Error> {
        let initialized = self.batches
            && matches!(&msg, JsonRpcMessage::Notification(n) if n.method == "notifications/initialized");
        self.send(msg).await?;
        if initialized {
            self.batch_version = facts.get::<crate::WireVersion>().map(|v| v.0.clone());
        }
        Ok(())
    }

    /// Queues the frame for the writer task; waits only while the queue is
    /// full. A write error surfaces on the next `send` (or `close`).
    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        let reset = self.batches
            && matches!(
                msg.method(),
                Some("initialize" | "notifications/initialized")
            );
        let frame = append_newline(self.codec.encode(&msg)?);
        if self
            .writer
            .queue(self.write_timeout)?
            .send(frame)
            .await
            .is_err()
        {
            return Err(self.writer.failure().await);
        }
        if reset {
            self.batch_version = None;
        }
        Ok(())
    }

    /// # Cancel safety
    /// Safe to drop part-way through a line. `self.buf` is the *resumable*
    /// accumulator rather than per-call scratch, which is what makes that true:
    /// both drivers poll this as one branch of a `select!` in a loop, so the
    /// future is dropped every time another branch wins, and `read_line_capped`
    /// has already consumed those bytes from the reader. Clearing on entry
    /// would discard them and hand the next call a truncated line, which
    /// decodes as garbage. The same goes for skipping an overlong line:
    /// `discarding` is a field so a dropped skip or oversized-response scan
    /// picks up where it left off.
    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        loop {
            if let Some(span) = self.batched.next() {
                let member = decode_message(&self.codec, &self.buf[span]);
                if self.batched.len() == 0 {
                    self.clear_line();
                    self.batched = Default::default();
                }
                return member.map(Some).map_err(StdioError::InvalidFrame);
            }
            match &self.discarding {
                DiscardState::None => {}
                DiscardState::SkipOnly => {
                    if !skip_line(&mut self.reader).await? {
                        self.discarding = DiscardState::None;
                        return Ok(None);
                    }
                    self.discarding = DiscardState::None;
                }
                DiscardState::Scanning(_) => {
                    return Err(self.finish_discarding_scan().await?);
                }
            }
            // Zero-copy fast path: when no partial line is buffered and the
            // reader already holds a complete newline-terminated frame, decode
            // directly from the reader's buffer without copying into `self.buf`.
            if self.buf.is_empty() {
                let available = self.reader.fill_buf().await?;
                if available.is_empty() {
                    return Ok(None);
                }
                if let Some(newline) = available.iter().position(|&b| b == b'\n') {
                    if newline > self.max_line_bytes {
                        let mut scanner = OversizedResponseScanner::new();
                        scanner.feed(&available[..newline]);
                        self.reader.consume(newline + 1);
                        return Err(oversized_error(scanner, self.max_line_bytes));
                    }
                    let line = &available[..newline];
                    // Only a negotiated batch needs to outlive this read. Keep
                    // its bytes for lazy delivery, just as for a fragmented line.
                    if self.batches
                        && let Some(spans) = batch_spans(
                            line,
                            self.batch_version.as_ref().map(ProtocolVersion::as_str),
                        )
                    {
                        if spans.is_ok() {
                            self.buf.extend_from_slice(line);
                        }
                        self.reader.consume(newline + 1);
                        self.batched = spans.map_err(StdioError::InvalidFrame)?;
                        continue;
                    }
                    let line = line.trim_ascii();
                    let decoded = (!line.is_empty()).then(|| decode_message(&self.codec, line));
                    self.reader.consume(newline + 1);
                    match decoded {
                        None => continue,
                        Some(Ok(msg)) => return Ok(Some(msg)),
                        Some(Err(frame)) => return Err(StdioError::InvalidFrame(frame)),
                    }
                }
            }
            match read_line_capped(&mut self.reader, &mut self.buf, self.max_line_bytes).await? {
                LineRead::Eof => return Ok(None),
                LineRead::TooLong => {
                    let mut scanner = OversizedResponseScanner::new();
                    scanner.feed(&self.buf);
                    self.clear_line();
                    if scanner.cannot_be_response() {
                        self.discarding = DiscardState::SkipOnly;
                        return Err(StdioError::LineTooLong {
                            max: self.max_line_bytes,
                        });
                    }
                    self.discarding = DiscardState::Scanning(Box::new(scanner));
                    return Err(self.finish_discarding_scan().await?);
                }
                LineRead::Line => {
                    if self.batches
                        && let Some(spans) = batch_spans(
                            &self.buf,
                            self.batch_version.as_ref().map(ProtocolVersion::as_str),
                        )
                    {
                        match spans {
                            Ok(spans) => {
                                self.batched = spans;
                                continue;
                            }
                            Err(error) => {
                                self.clear_line();
                                return Err(StdioError::InvalidFrame(error));
                            }
                        }
                    }
                    let line = self.buf.trim_ascii();
                    let decoded = (!line.is_empty()).then(|| decode_message(&self.codec, line));
                    self.clear_line();
                    if let Some(frame) = decoded {
                        return frame.map(Some).map_err(StdioError::InvalidFrame);
                    }
                }
            }
        }
    }

    /// Writes out everything queued, then flushes.
    async fn close(self) -> Result<(), Self::Error> {
        match self.writer {
            Writer::Idle(mut writer) => writer.flush().await?,
            Writer::Running { queue, task } => {
                drop(queue);
                task.await.map_err(std::io::Error::other)??;
            }
            Writer::Stopped => {}
        }
        Ok(())
    }
}

/// Newline-delimited JSON over the process's stdin/stdout.
pub type StdioTransport<C = DefaultCodec> = LineTransport<BufReader<StdinReader>, Stdout, C>;

/// A [`StdioTransport`] over the process's stdin/stdout with the [`DefaultCodec`].
#[must_use]
pub fn stdio() -> StdioTransport {
    LineTransport::new(
        BufReader::new(StdinReader::new()),
        tokio::io::stdout(),
        DefaultCodec,
    )
}

/// The process's stdin, read on a thread of its own.
///
/// `tokio::io::stdin()` reads on the runtime's blocking pool with an ordinary
/// read that can't be cancelled, and dropping a runtime "will block
/// indefinitely for spawned blocking tasks". A server whose shutdown token
/// fired returned from `serve` and then hung at the end of `main` until the
/// client wrote another line or closed the pipe, so the client had to kill
/// it. A plain thread holds nothing the runtime waits for: it stays blocked in
/// its read and ends with the process.
///
/// The thread is the process's, not the reader's: it starts with the first
/// `StdinReader` and feeds every later one, one at a time. A dropped reader
/// hands back what it had read and not yet passed on, so a server that stops
/// serving stdio and serves it again carries on where it stopped. (A reader
/// that owned its thread couldn't stop it, since the thread sits in a read
/// that can't be interrupted, so the next reader was refused for as long as
/// stdin stayed open, and the old thread dropped the first line it read.)
pub struct StdinReader(Option<StreamReader<StdinChunks, Bytes>>);

/// What the stdin thread has read, in order: a chunk a dropped reader
/// handed back first, then the channel the thread writes to.
struct StdinChunks {
    front: Option<Bytes>,
    chunks: mpsc::Receiver<std::io::Result<Bytes>>,
}

impl futures::Stream for StdinChunks {
    type Item = std::io::Result<Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if let Some(front) = self.front.take() {
            return std::task::Poll::Ready(Some(Ok(front)));
        }
        self.chunks.poll_recv(cx)
    }
}

/// The process's stdin: not read yet, waiting for a reader, or in one.
enum Stdin {
    Unread,
    Idle(StdinChunks),
    Reading,
}

static STDIN: std::sync::Mutex<Stdin> = std::sync::Mutex::new(Stdin::Unread);

fn stdin_state() -> std::sync::MutexGuard<'static, Stdin> {
    STDIN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl core::fmt::Debug for StdinReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StdinReader").finish_non_exhaustive()
    }
}

impl StdinReader {
    /// Read the process's stdin from where the last reader stopped, starting
    /// the thread that reads it on first use.
    ///
    /// # Errors
    /// [`std::io::ErrorKind::AlreadyExists`] while another `StdinReader` is
    /// alive (two readers would split stdin's lines between them), or the OS
    /// error if the thread can't be started.
    pub fn try_new() -> std::io::Result<Self> {
        let mut state = stdin_state();
        let chunks = match std::mem::replace(&mut *state, Stdin::Reading) {
            Stdin::Idle(chunks) => chunks,
            Stdin::Reading => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "a StdinReader is already active in this process",
                ));
            }
            Stdin::Unread => match start_stdin_thread() {
                Ok(chunks) => chunks,
                Err(e) => {
                    *state = Stdin::Unread;
                    return Err(e);
                }
            },
        };
        Ok(Self(Some(StreamReader::new(chunks))))
    }

    /// Read the process's stdin from where the last reader stopped.
    ///
    /// # Panics
    /// While another `StdinReader` is alive, or if the OS refuses to start
    /// the thread; use [`try_new`](Self::try_new) to handle those without
    /// panicking.
    #[must_use]
    pub fn new() -> Self {
        Self::try_new().expect("start reading stdin")
    }
}

/// Start the thread that reads stdin for the life of the process.
fn start_stdin_thread() -> std::io::Result<StdinChunks> {
    let (tx, rx) = mpsc::channel::<std::io::Result<Bytes>>(4);
    std::thread::Builder::new()
        .name("turbomcp-stdin".into())
        .spawn(move || {
            use std::io::Read as _;
            let mut stdin = std::io::stdin().lock();
            let mut buf = vec![0u8; 8192];
            loop {
                let chunk = match stdin.read(&mut buf) {
                    Ok(0) => break, // EOF: dropping `tx` ends the stream
                    Ok(n) => Ok(Bytes::copy_from_slice(&buf[..n])),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => Err(e),
                };
                let failed = chunk.is_err();
                // The receiver lives in `STDIN` between readers, so this
                // fails only if the process is tearing down.
                if tx.blocking_send(chunk).is_err() || failed {
                    break;
                }
            }
        })?;
    Ok(StdinChunks {
        front: None,
        chunks: rx,
    })
}

impl Drop for StdinReader {
    fn drop(&mut self) {
        if let Some(reader) = self.0.take() {
            let (mut chunks, rest) = reader.into_inner_with_chunk();
            chunks.front = rest.or(chunks.front);
            *stdin_state() = Stdin::Idle(chunks);
        }
    }
}

impl Default for StdinReader {
    fn default() -> Self {
        Self::new()
    }
}

impl tokio::io::AsyncRead for StdinReader {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut self.get_mut().0 {
            Some(reader) => std::pin::Pin::new(reader).poll_read(cx, buf),
            None => std::task::Poll::Ready(Ok(())),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn transport(
        input: &'static [u8],
    ) -> LineTransport<BufReader<&'static [u8]>, Vec<u8>, DefaultCodec> {
        LineTransport::new(BufReader::new(input), Vec::new(), DefaultCodec)
    }

    const PING: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";

    #[tokio::test]
    async fn reads_a_framed_line_then_clean_eof() {
        let mut t = transport(PING);
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
        assert!(
            t.recv().await.unwrap().is_none(),
            "clean EOF after the frame"
        );
    }

    #[tokio::test]
    async fn final_line_without_newline_still_parses() {
        // No trailing `\n`: the EOF path must still yield the buffered frame.
        let mut t = transport(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}");
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    /// A batch is refused unless the transport opted in, and then each member
    /// arrives as if it came alone, a bad one as its own error.
    #[tokio::test]
    async fn a_batch_is_taken_apart_only_when_asked() {
        let line: &[u8] = b"[{\"jsonrpc\":\"2.0\",\"method\":\"notifications/x\"},7,{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]\n";
        let mut refused = transport(line);
        assert!(matches!(
            refused.recv().await,
            Err(StdioError::InvalidFrame(_))
        ));
        let mut taken = transport(line).with_batches();
        taken
            .send_with(
                turbomcp_core::JsonRpcNotification::new("notifications/initialized", None).into(),
                Extensions::new().with(crate::WireVersion(ProtocolVersion::V2025_03_26)),
            )
            .await
            .unwrap();
        assert!(matches!(
            taken.recv().await.unwrap(),
            Some(JsonRpcMessage::Notification(_))
        ));
        assert!(matches!(
            taken.recv().await,
            Err(StdioError::InvalidFrame(_))
        ));
        assert!(matches!(
            taken.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
        assert!(taken.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn batch_permission_requires_initialization_and_resets_on_renegotiation() {
        let line = b"[{\"jsonrpc\":\"2.0\",\"method\":\"notifications/x\"}]\n";
        let mut transport = LineTransport::new(
            std::io::Cursor::new(line.repeat(3)),
            Vec::new(),
            DefaultCodec,
        )
        .with_batches();
        let facts = || Extensions::new().with(crate::WireVersion(ProtocolVersion::V2025_03_26));
        transport
            .send_with(
                turbomcp_core::JsonRpcRequest::new(1, "ping", None).into(),
                facts(),
            )
            .await
            .unwrap();
        assert!(matches!(
            transport.recv().await,
            Err(StdioError::InvalidFrame(_))
        ));
        transport
            .send_with(
                turbomcp_core::JsonRpcNotification::new("notifications/initialized", None).into(),
                facts(),
            )
            .await
            .unwrap();
        assert!(matches!(
            transport.recv().await.unwrap(),
            Some(JsonRpcMessage::Notification(_))
        ));
        transport
            .send_with(
                turbomcp_core::JsonRpcRequest::new(2, "initialize", None).into(),
                facts(),
            )
            .await
            .unwrap();
        assert!(matches!(
            transport.recv().await,
            Err(StdioError::InvalidFrame(_))
        ));
    }

    #[tokio::test]
    async fn blank_keepalive_lines_are_skipped() {
        let mut t = transport(b"\n  \n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n");
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    /// One bad line costs one frame: the error is recoverable and the next
    /// line reads normally.
    #[tokio::test]
    async fn a_bad_line_is_recoverable_and_the_next_one_reads() {
        let mut t = transport(
            b"Server starting...\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"x\",\"params\":\"s\"}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
        );
        let banner =
            LineTransport::<BufReader<&[u8]>, Vec<u8>>::invalid_frame(t.recv().await.unwrap_err())
                .expect("recoverable");
        assert_eq!(banner.code, turbomcp_core::codes::PARSE_ERROR);
        let params =
            LineTransport::<BufReader<&[u8]>, Vec<u8>>::invalid_frame(t.recv().await.unwrap_err())
                .expect("recoverable");
        assert_eq!(params.id, Some(turbomcp_core::RequestId::Number(7)));
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    /// An overlong line is refused without being buffered, and the frame
    /// after it still arrives.
    #[tokio::test]
    async fn an_overlong_line_is_skipped_and_reading_resumes() {
        let mut input = vec![b'a'; 4096];
        input.push(b'\n');
        input.extend_from_slice(PING);
        let input: &'static [u8] = input.leak();
        let mut t = LineTransport::new(BufReader::new(input), Vec::new(), DefaultCodec)
            .with_max_line_bytes(64);
        assert!(matches!(
            t.recv().await.unwrap_err(),
            StdioError::LineTooLong { max: 64 }
        ));
        assert!(t.buf.capacity() <= 64, "the flood was never buffered");
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    #[tokio::test]
    async fn an_unterminated_flood_is_rejected_not_buffered() {
        // A single 4 KiB line with no `\n`, against an 8-byte cap: the read must
        // stop and error rather than growing the buffer to hold it all (the
        // memory-DoS guard for untrusted socket peers).
        let flood: &'static [u8] = vec![b'a'; 4096].leak();
        let mut t = LineTransport::new(BufReader::new(flood), Vec::new(), DefaultCodec)
            .with_max_line_bytes(8);
        assert!(matches!(
            t.recv().await.unwrap_err(),
            StdioError::LineTooLong { max: 8 }
        ));
    }

    #[tokio::test]
    async fn complete_line_in_buffer_decodes_without_copying_into_buf() {
        let mut t = transport(PING);
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
        assert_eq!(
            t.buf.capacity(),
            0,
            "single-chunk frame must not allocate scratch buf"
        );
        assert!(t.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn max_line_bytes_usize_max_does_not_overflow() {
        let mut t = transport(PING).with_max_line_bytes(usize::MAX);
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
        // Also exercise the multi-chunk path through `read_line_capped`.
        let (mut peer, io) = tokio::io::duplex(64);
        let mut t = LineTransport::new(BufReader::new(io), Vec::new(), DefaultCodec)
            .with_max_line_bytes(usize::MAX);
        peer.write_all(&PING[..16]).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), t.recv())
                .await
                .is_err()
        );
        peer.write_all(&PING[16..]).await.unwrap();
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    #[tokio::test]
    async fn a_frame_at_the_cap_still_parses() {
        // The cap bounds the flood but must not reject a legitimate frame that
        // fits: PING is well under 4 KiB.
        let mut t = transport(PING).with_max_line_bytes(4096);
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    /// A frame far bigger than the pipe doesn't stop this side reading: the
    /// peer here writes before it reads, as a sequential server loop does,
    /// and when `send` wrote inline both sides blocked on a full pipe.
    #[tokio::test]
    async fn a_large_write_does_not_block_reading() {
        let (ours, theirs) = tokio::io::duplex(8 * 1024);
        let (our_read, our_write) = tokio::io::split(ours);
        let (their_read, mut their_write) = tokio::io::split(theirs);
        let mut t = LineTransport::new(BufReader::new(our_read), our_write, DefaultCodec);

        let big = "x".repeat(1024 * 1024);
        let peer = tokio::spawn(async move {
            let reply =
                format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"blob\":\"{big}\"}}}}\n");
            their_write.write_all(reply.as_bytes()).await.unwrap();
            let mut line = String::new();
            BufReader::new(their_read)
                .read_line(&mut line)
                .await
                .unwrap();
            line.len()
        });

        let request = JsonRpcMessage::Request(turbomcp_core::JsonRpcRequest::new(
            2,
            "tools/call",
            Some(serde_json::json!({ "blob": "y".repeat(1024 * 1024) })),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            t.send(request).await.expect("queued");
            let reply = t.recv().await.expect("read").expect("a frame");
            assert!(matches!(reply, JsonRpcMessage::Response(_)));
        })
        .await
        .expect("both directions progressed");
        assert!(
            peer.await.unwrap() > 1024 * 1024,
            "the peer got the whole frame"
        );
        t.close().await.expect("closed");
    }

    /// `close` writes out what is still queued.
    #[tokio::test]
    async fn close_flushes_the_queue() {
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let mut t = LineTransport::new(BufReader::new(tokio::io::empty()), ours, DefaultCodec);
        for id in 0..10 {
            t.send(turbomcp_core::JsonRpcRequest::new(id, "ping", None).into())
                .await
                .unwrap();
        }
        t.close().await.unwrap();
        let mut out = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut theirs, &mut out)
            .await
            .unwrap();
        assert_eq!(out.lines().count(), 10);
    }

    /// A `close` cut short (the drain deadline dropping it) stops the writer
    /// task rather than leaving it detached, blocked on a stalled stream for
    /// as long as the process runs.
    #[tokio::test]
    async fn a_close_cut_short_stops_the_writer() {
        struct Stalled(Arc<std::sync::atomic::AtomicBool>);
        impl AsyncWrite for Stalled {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Pending
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }
        }
        impl Drop for Stalled {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut t = LineTransport::new(
            BufReader::new(tokio::io::empty()),
            Stalled(Arc::clone(&dropped)),
            DefaultCodec,
        );
        t.send(turbomcp_core::JsonRpcRequest::new(1, "ping", None).into())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), t.close())
                .await
                .is_err(),
            "the stream never takes a byte, so close can't finish"
        );
        for _ in 0..100 {
            if dropped.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the writer task outlived the close that gave up on it");
    }

    /// `recv` must be cancel safe, because both drivers poll it as one branch
    /// of a `select!` in a loop: every time another branch wins, this future is
    /// dropped part-way through a line. The bytes it already took are gone from
    /// the reader, so they have to survive in the transport and the next call
    /// has to resume on top of them.
    #[tokio::test]
    async fn a_partly_read_line_survives_the_future_being_dropped() {
        let (mut peer, io) = tokio::io::duplex(64);
        let mut t = LineTransport::new(BufReader::new(io), Vec::new(), DefaultCodec);

        // Half a frame, no newline: `recv` consumes it and then waits.
        peer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"me")
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), t.recv())
                .await
                .is_err(),
            "the frame is incomplete, so recv should still be waiting"
        );

        // The rest arrives after the dropped future would have discarded it.
        peer.write_all(b"thod\":\"ping\"}\n").await.unwrap();
        let msg = t
            .recv()
            .await
            .expect("the resumed read must not see a truncated line")
            .expect("a frame");
        let JsonRpcMessage::Request(req) = msg else {
            panic!("expected a request");
        };
        assert_eq!(req.method, "ping");
    }

    #[tokio::test]
    async fn oversized_response_correlates_numeric_and_string_ids_before_and_after_payload() {
        let big = "x".repeat(512);
        let cases = [
            (
                format!("{{\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{{\"blob\":\"{big}\"}}}}\n"),
                RequestId::Number(42),
            ),
            (
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"result\":{{\"blob\":\"{big}\"}},\"id\":\"req-99\"}}\n"
                ),
                RequestId::String("req-99".into()),
            ),
            (
                format!(
                    "\u{feff}{{\"jsonrpc\":\"2.0\",\"error\":{{\"code\":-32603,\"message\":\"{big}\",\"id\":999}},\"id\":\"err-7\"}}\r\n"
                ),
                RequestId::String("err-7".into()),
            ),
            (
                format!(
                    "{{\"jsonrpc\":\"2.0\",\"result\":{{\"nested\":\"}}}}fake\\\",\\\"id\\\":999\",\"blob\":\"{big}\"}},\"id\":7}}\n"
                ),
                RequestId::Number(7),
            ),
        ];

        for (raw, expected_id) in cases {
            let mut input = raw.into_bytes();
            input.extend_from_slice(PING);
            // Fast path (single chunk in BufReader) AND slow 1-byte chunked path.
            for buf_cap in [8192, 1] {
                let reader = BufReader::with_capacity(buf_cap, std::io::Cursor::new(input.clone()));
                let mut t =
                    LineTransport::new(reader, Vec::new(), DefaultCodec).with_max_line_bytes(64);
                let err = t.recv().await.unwrap_err();
                let frame =
                    LineTransport::<BufReader<std::io::Cursor<Vec<u8>>>, Vec<u8>>::invalid_frame(
                        err,
                    )
                    .expect("oversized response is a recoverable invalid frame");
                assert_eq!(frame.id, Some(expected_id.clone()));
                assert!(frame.is_response, "must be tagged as a response");
                assert_eq!(frame.code, turbomcp_core::codes::INVALID_REQUEST);
                assert!(t.buf.capacity() <= 64, "oversized body was never buffered");
                // Next frame still arrives intact.
                assert!(matches!(
                    t.recv().await.unwrap(),
                    Some(JsonRpcMessage::Request(_))
                ));
                assert!(t.recv().await.unwrap().is_none());
            }
        }
    }

    #[tokio::test]
    async fn oversized_request_and_duplicate_id_are_not_misclassified_as_responses() {
        let big = "x".repeat(256);
        let req = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{{\"b\":\"{big}\"}}}}\n"
        );
        let dup = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"{big}\",\"id\":2}}\n");
        for raw in [req, dup] {
            let mut input = raw.into_bytes();
            input.extend_from_slice(PING);
            let mut t = LineTransport::new(
                BufReader::with_capacity(16, std::io::Cursor::new(input)),
                Vec::new(),
                DefaultCodec,
            )
            .with_max_line_bytes(64);
            assert!(matches!(
                t.recv().await.unwrap_err(),
                StdioError::LineTooLong { max: 64 }
            ));
            assert!(matches!(
                t.recv().await.unwrap(),
                Some(JsonRpcMessage::Request(_))
            ));
        }
    }

    #[tokio::test]
    async fn oversized_response_scan_is_cancel_safe_across_chunk_drops() {
        let (mut peer, io) = tokio::io::duplex(1024);
        let mut t = LineTransport::new(BufReader::new(io), Vec::new(), DefaultCodec)
            .with_max_line_bytes(64);

        let part1 = format!("{{\"jsonrpc\":\"2.0\",\"result\":\"{}\"", "a".repeat(120));
        peer.write_all(part1.as_bytes()).await.unwrap();
        // Exceeds cap while waiting for `\n`: dropping the future mid-scan
        // must preserve scanner state.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), t.recv())
                .await
                .is_err()
        );
        peer.write_all(b",\"id\":123}\n").await.unwrap();
        peer.write_all(PING).await.unwrap();

        let err = t.recv().await.unwrap_err();
        let frame =
            LineTransport::<BufReader<tokio::io::DuplexStream>, Vec<u8>>::invalid_frame(err)
                .expect("recoverable invalid frame");
        assert_eq!(frame.id, Some(RequestId::Number(123)));
        assert!(frame.is_response);
        assert!(matches!(
            t.recv().await.unwrap(),
            Some(JsonRpcMessage::Request(_))
        ));
    }

    #[tokio::test]
    async fn vectored_batch_write_handles_partial_writes() {
        struct PartialVectoredWriter {
            buf: Arc<parking_lot::Mutex<Vec<u8>>>,
            max_per_write: usize,
        }
        impl AsyncWrite for PartialVectoredWriter {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                src: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                let take = src.len().min(self.max_per_write);
                self.buf.lock().extend_from_slice(&src[..take]);
                std::task::Poll::Ready(Ok(take))
            }
            fn poll_write_vectored(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                bufs: &[IoSlice<'_>],
            ) -> std::task::Poll<std::io::Result<usize>> {
                let mut written = 0usize;
                let mut out = self.buf.lock();
                for slice in bufs {
                    let rem = self.max_per_write - written;
                    if rem == 0 {
                        break;
                    }
                    let take = slice.len().min(rem);
                    out.extend_from_slice(&slice[..take]);
                    written += take;
                }
                std::task::Poll::Ready(Ok(written))
            }
            fn is_write_vectored(&self) -> bool {
                true
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let out = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writer = PartialVectoredWriter {
            buf: Arc::clone(&out),
            max_per_write: 7,
        };
        let mut t = LineTransport::new(BufReader::new(tokio::io::empty()), writer, DefaultCodec);
        for id in 1..=12 {
            t.send(turbomcp_core::JsonRpcRequest::new(id, "ping", None).into())
                .await
                .unwrap();
        }
        t.close().await.unwrap();
        let text = String::from_utf8(out.lock().clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 12);
        for (i, line) in lines.iter().enumerate() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["id"], (i + 1) as i64);
        }
    }
}
