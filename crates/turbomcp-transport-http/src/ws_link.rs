//! JSON-RPC over a WebSocket: one frame per message, in both directions.
//! Shared by the server route (axum's socket) and the client transport
//! (tungstenite's).
//!
//! Writes run on a task of their own behind a bounded queue, so a frame the
//! peer is slow to take never stops this side reading, which is how a stdio
//! pipe deadlocked before it got the same treatment. The keepalive's state
//! lives in the link, not in the `recv` future: both drivers drop and recreate
//! that future every time another branch wins, and a count kept in it reset
//! on every outbound write, so a connection with steady outbound traffic was
//! never probed at all.
//!
//! What only one side uses is gated on that side's WebSocket half
//! (`websocket-server` or `websocket-client`, or `websocket` with `server` or
//! `client`): either half builds alone, with the other side's plain feature on.

use std::sync::Arc;

use parking_lot::Mutex;
use std::time::Duration;

use bytes::Bytes;
use futures::stream::SplitStream;
use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use turbomcp_core::codec::{Codec, CodecError, DefaultCodec, decode_message};
use turbomcp_core::{InvalidFrame, JsonRpcMessage};
use turbomcp_service::{CancellationToken, Transport};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Failures on a WebSocket link.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WsError {
    /// The socket failed: I/O, the WebSocket protocol, or the handshake.
    #[error("websocket error: {0}")]
    Socket(#[source] BoxError),
    /// A frame could not be encoded.
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),
    /// An outbound frame was not valid UTF-8 (a text frame must be).
    #[error("outbound frame was not valid UTF-8")]
    Utf8,
    /// One inbound message wasn't a valid JSON-RPC message. Recoverable:
    /// WebSocket framing delivers the next one intact.
    #[error("invalid frame: {0}")]
    InvalidFrame(InvalidFrame),
    /// The writer stopped (the socket closed under it).
    #[error("the websocket writer has stopped")]
    Closed,
}

impl From<WsError> for turbomcp_service::ProtocolError {
    fn from(err: WsError) -> Self {
        match err {
            WsError::Codec(e) => Self::Parse(e.to_string()),
            WsError::InvalidFrame(frame) => Self::Parse(frame.to_string()),
            other => Self::Transport(format!("websocket: {other}")),
        }
    }
}

/// What an inbound message carries.
pub(crate) enum Read<'a> {
    /// A text or binary frame: one JSON-RPC message.
    Data(&'a [u8]),
    /// The peer closed.
    Close,
    /// Ping, pong or a raw frame: the library answers pings itself.
    Skip,
}

/// The one thing that differs between axum's and tungstenite's sockets.
pub(crate) trait Frame: Send + Sized + 'static {
    fn text(frame: Bytes) -> Result<Self, WsError>;
    fn ping() -> Self;
    fn close(code: u16, reason: &'static str) -> Self;
    fn read(&self) -> Read<'_>;
}

/// Close codes (RFC 6455 §7.4.1).
pub(crate) mod close {
    pub(crate) const NORMAL: u16 = 1000;
    pub(crate) const GOING_AWAY: u16 = 1001;
    #[cfg(feature = "websocket-server")]
    pub(crate) const POLICY: u16 = 1008;
}

/// Probe a connection that has sent nothing for `interval`, and give up on
/// it after `max_idle_pings` unanswered probes (`None` pings forever).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Keepalive {
    pub(crate) interval: Duration,
    pub(crate) max_idle_pings: Option<u32>,
}

/// The code a link closes with, settable after the link has been handed to
/// a driver (a credential expiring mid-connection).
#[derive(Clone, Debug)]
pub(crate) struct CloseWith(Arc<Mutex<Option<(u16, &'static str)>>>);

impl CloseWith {
    #[cfg(feature = "websocket-server")]
    pub(crate) fn set(&self, code: u16, reason: &'static str) {
        *self.0.lock() = Some((code, reason));
    }

    fn get(&self) -> Option<(u16, &'static str)> {
        *self.0.lock()
    }
}

/// Frames waiting for the writer before `send` waits too.
const WRITE_QUEUE: usize = 64;

pub(crate) struct Link<M, R> {
    frames: R,
    out: mpsc::Sender<M>,
    writer: Option<JoinHandle<Result<(), BoxError>>>,
    codec: DefaultCodec,
    keepalive: Option<Keepalive>,
    last_inbound: Instant,
    idle_pings: u32,
    close_with: CloseWith,
    going_away: Option<CancellationToken>,
    network: turbomcp_service::NetworkFacts,
    /// Charged once per inbound request; see [`Link::rate_limited`].
    #[cfg(feature = "websocket-server")]
    rate: Option<(
        Arc<dyn turbomcp_service::AsyncRateLimiter>,
        turbomcp_service::RateKey,
    )>,
    /// Decoded inbound message waiting on an async rate-limit check, kept on
    /// `self` so cancelling `recv()` mid-check never silently drops a frame.
    #[cfg(feature = "websocket-server")]
    pending_inbound: Option<JsonRpcMessage>,
    /// The refusal of a request over the rate limit, waiting for room in the
    /// write queue: kept on `self` for the same reason, and so a busy writer
    /// delays it rather than losing it.
    #[cfg(feature = "websocket-server")]
    pending_outbound: Option<M>,
}

impl<M, R> Drop for Link<M, R> {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.abort();
        }
    }
}

impl<M, S, E> Link<M, SplitStream<S>>
where
    M: Frame,
    S: Stream<Item = Result<M, E>> + Sink<M, Error = E> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    /// Split `socket` and start its writer.
    pub(crate) fn new(socket: S, keepalive: Option<Keepalive>) -> Self {
        let (sink, frames) = socket.split();
        let (out, queue) = mpsc::channel(WRITE_QUEUE);
        Self {
            frames,
            out,
            writer: Some(tokio::spawn(write(sink, queue))),
            codec: DefaultCodec,
            keepalive,
            last_inbound: Instant::now(),
            idle_pings: 0,
            close_with: CloseWith(Arc::default()),
            going_away: None,
            network: turbomcp_service::NetworkFacts::websocket(),
            #[cfg(feature = "websocket-server")]
            rate: None,
            #[cfg(feature = "websocket-server")]
            pending_inbound: None,
            #[cfg(feature = "websocket-server")]
            pending_outbound: None,
        }
    }
}

impl<M, R> Link<M, R> {
    /// The connection this link carries, as its endpoint knows it (the
    /// other end's address, chiefly).
    pub(crate) fn with_network(mut self, network: turbomcp_service::NetworkFacts) -> Self {
        self.network = network;
        self
    }

    #[cfg(feature = "websocket-client")]
    pub(crate) fn set_keepalive(&mut self, keepalive: Option<Keepalive>) {
        self.keepalive = keepalive;
    }

    /// Charge every inbound request against `key`, as HTTP charges every
    /// POST: one over budget is answered with an error naming when to retry,
    /// and never dispatched. Charging only the upgrade let one connection
    /// call tools without limit.
    #[cfg(feature = "websocket-server")]
    pub(crate) fn rate_limited(
        mut self,
        limiter: Arc<dyn turbomcp_service::AsyncRateLimiter>,
        key: turbomcp_service::RateKey,
    ) -> Self {
        self.rate = Some((limiter, key));
        self
    }

    /// Where to set the code this link closes with.
    #[cfg(feature = "websocket-server")]
    pub(crate) fn close_with(&self) -> CloseWith {
        self.close_with.clone()
    }

    /// Close with `1001 Going Away` rather than `1000` once `token` fires:
    /// the peer should know the server left, not that the exchange finished.
    #[cfg(feature = "websocket-server")]
    pub(crate) fn going_away_on(mut self, token: CancellationToken) -> Self {
        self.going_away = Some(token);
        self
    }
}

/// The answer to `msg` when it's a request over the rate limit: the error HTTP
/// sends with its `429`, with the wait in `data`. Free function (rather than
/// `&self`) so `Link::recv` stays `Send` without requiring `R: Sync`.
#[cfg(feature = "websocket-server")]
enum RateCheck {
    Allow,
    Refuse(Box<JsonRpcMessage>),
    Drop,
}

#[cfg(feature = "websocket-server")]
async fn check_budget(
    rate: Option<&(
        Arc<dyn turbomcp_service::AsyncRateLimiter>,
        turbomcp_service::RateKey,
    )>,
    msg: &JsonRpcMessage,
) -> RateCheck {
    let Some((limiter, key)) = rate else {
        return RateCheck::Allow;
    };
    match msg {
        JsonRpcMessage::Request(req) => {
            let Err(retry_after) = limiter.charge(key).await else {
                return RateCheck::Allow;
            };
            let error = turbomcp_core::JsonRpcError {
                code: turbomcp_core::codes::SERVER_ERROR,
                message: "rate limit exceeded".into(),
                data: Some(serde_json::json!({
                    "retryAfterMs": u64::try_from(retry_after.as_millis()).unwrap_or(u64::MAX),
                })),
            };
            RateCheck::Refuse(Box::new(
                turbomcp_core::JsonRpcResponse::error(req.id.clone(), error).into(),
            ))
        }
        // What lets a client stop work or finish its handshake costs the
        // server nothing to honor, and dropping it leaves a cancelled call
        // running or a session never initialized.
        JsonRpcMessage::Notification(n)
            if n.method == "notifications/cancelled" || n.method == "notifications/initialized" =>
        {
            RateCheck::Allow
        }
        JsonRpcMessage::Notification(_) => {
            if limiter.charge(key).await.is_err() {
                RateCheck::Drop
            } else {
                RateCheck::Allow
            }
        }
        JsonRpcMessage::Response(_) => RateCheck::Allow,
    }
}

async fn write<M, K>(mut sink: K, mut queue: mpsc::Receiver<M>) -> Result<(), BoxError>
where
    K: Sink<M> + Unpin,
    K::Error: std::error::Error + Send + Sync + 'static,
{
    const MAX_BATCH: usize = 32;
    let mut pending = 0usize;
    while let Some(frame) = queue.recv().await {
        sink.feed(frame).await?;
        pending += 1;
        if pending >= MAX_BATCH || queue.is_empty() {
            sink.flush().await?;
            pending = 0;
        }
    }
    sink.close().await?;
    Ok(())
}

impl<M, R, E> Link<M, R>
where
    M: Frame,
    R: Stream<Item = Result<M, E>> + Unpin + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    async fn next_frame(&mut self) -> Result<Option<M>, WsError> {
        loop {
            let next = match self.keepalive {
                None => self.frames.next().await,
                Some(keepalive) => {
                    let deadline = keepalive
                        .interval
                        .checked_mul(self.idle_pings.saturating_add(1))
                        .and_then(|d| self.last_inbound.checked_add(d));
                    let waited = match deadline {
                        Some(deadline) => {
                            tokio::time::timeout_at(deadline, self.frames.next()).await
                        }
                        None => Ok(self.frames.next().await),
                    };
                    match waited {
                        Ok(next) => next,
                        Err(_idle) => {
                            if keepalive
                                .max_idle_pings
                                .is_some_and(|max| self.idle_pings >= max)
                            {
                                tracing::debug!(
                                    idle_pings = self.idle_pings,
                                    "websocket peer answered no pings; closing"
                                );
                                return Ok(None);
                            }
                            self.idle_pings = self.idle_pings.saturating_add(1);
                            // A full queue means the writer is busy; the next
                            // interval probes again.
                            let _ = self.out.try_send(M::ping());
                            continue;
                        }
                    }
                }
            };
            // Anything inbound, a pong included, proves the peer is there.
            self.last_inbound = Instant::now();
            self.idle_pings = 0;
            return match next {
                None => Ok(None),
                Some(frame) => frame.map(Some).map_err(|e| WsError::Socket(Box::new(e))),
            };
        }
    }
}

impl<M, R, E> Transport for Link<M, R>
where
    M: Frame,
    R: Stream<Item = Result<M, E>> + Unpin + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    type Error = WsError;

    fn capabilities(&self) -> turbomcp_service::TransportCapabilities {
        turbomcp_service::TransportCapabilities::new().with_network(self.network.clone())
    }

    fn invalid_frame(error: WsError) -> Result<InvalidFrame, WsError> {
        match error {
            WsError::InvalidFrame(frame) => Ok(frame),
            other => Err(other),
        }
    }

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), WsError> {
        let frame = M::text(self.codec.encode(&msg)?)?;
        if self.out.send(frame).await.is_err() {
            return Err(WsError::Closed);
        }
        Ok(())
    }

    /// # Cancel safety
    /// Safe to drop: a frame is either taken whole or left in the stream, the
    /// keepalive's deadline and count live in the link, and so do a message
    /// waiting on its rate-limit check and a refusal waiting for room.
    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, WsError> {
        loop {
            // A refusal goes out before anything more is read: waiting for
            // room in the queue is what holds a client sending faster than
            // the server answers. Dropping it when the queue was full (when
            // the server is busiest) left the client waiting on that id
            // forever.
            #[cfg(feature = "websocket-server")]
            if self.pending_outbound.is_some() {
                let room = self.out.reserve().await.map_err(|_| WsError::Closed)?;
                if let Some(refusal) = self.pending_outbound.take() {
                    room.send(refusal);
                }
            }
            #[cfg(feature = "websocket-server")]
            if let Some(msg) = self.pending_inbound.as_ref() {
                match check_budget(self.rate.as_ref(), msg).await {
                    RateCheck::Allow => return Ok(self.pending_inbound.take()),
                    RateCheck::Refuse(refusal) => {
                        self.pending_inbound = None;
                        self.pending_outbound = Some(M::text(self.codec.encode(&*refusal)?)?);
                        continue;
                    }
                    RateCheck::Drop => {
                        self.pending_inbound = None;
                        continue;
                    }
                }
            }
            let Some(frame) = self.next_frame().await? else {
                return Ok(None);
            };
            match frame.read() {
                Read::Data(bytes) => {
                    let msg = decode_message(&self.codec, bytes).map_err(WsError::InvalidFrame)?;
                    // Keep `msg` in `pending_inbound` across the async rate-limit
                    // check so cancelling `recv` mid-check never drops a frame.
                    #[cfg(feature = "websocket-server")]
                    {
                        self.pending_inbound = Some(msg);
                    }
                    #[cfg(not(feature = "websocket-server"))]
                    {
                        return Ok(Some(msg));
                    }
                }
                Read::Close => return Ok(None),
                Read::Skip => {}
            }
        }
    }

    /// Best-effort: a peer that already closed gets nothing more, and that is
    /// not a failure of this side.
    async fn close(self) -> Result<(), WsError> {
        const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        self.graceful_shutdown(std::time::Instant::now() + CLOSE_TIMEOUT)
            .await
    }

    /// Best-effort close bounded by `deadline`. The writer task is aborted if
    /// the deadline passes or this future is dropped, so a stalled socket
    /// never leaves a detached writer running.
    async fn graceful_shutdown(mut self, deadline: std::time::Instant) -> Result<(), WsError> {
        struct AbortOnDrop<T>(Option<JoinHandle<T>>);
        impl<T> Drop for AbortOnDrop<T> {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    handle.abort();
                }
            }
        }

        let (code, reason) = self.close_with.get().unwrap_or_else(|| {
            if self
                .going_away
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                (close::GOING_AWAY, "server shutting down")
            } else {
                (close::NORMAL, "")
            }
        });
        let deadline = tokio::time::Instant::from_std(deadline);
        let mut writer = AbortOnDrop(self.writer.take());
        let _ = tokio::time::timeout_at(deadline, self.out.send(M::close(code, reason))).await;
        drop(self);
        if let Some(handle) = writer.0.as_mut() {
            match tokio::time::timeout_at(deadline, handle).await {
                Ok(Ok(Err(e))) => {
                    tracing::debug!(error = %e, "websocket close did not complete cleanly");
                }
                Err(_) => {
                    tracing::debug!("websocket close writer flush timed out");
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "websocket-server"))]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures::channel::mpsc as fmpsc;

    #[derive(Debug)]
    enum TestFrame {
        Text(Bytes),
        Ping,
        Close,
    }

    impl Frame for TestFrame {
        fn text(frame: Bytes) -> Result<Self, WsError> {
            Ok(Self::Text(frame))
        }

        fn ping() -> Self {
            Self::Ping
        }

        fn close(_code: u16, _reason: &'static str) -> Self {
            Self::Close
        }

        fn read(&self) -> Read<'_> {
            match self {
                Self::Text(bytes) => Read::Data(bytes),
                Self::Close => Read::Close,
                Self::Ping => Read::Skip,
            }
        }
    }

    /// A socket whose far end reads only when the test says.
    struct Socket {
        inbound: fmpsc::UnboundedReceiver<TestFrame>,
        outbound: fmpsc::Sender<TestFrame>,
    }

    impl Stream for Socket {
        type Item = Result<TestFrame, std::io::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.inbound.poll_next_unpin(cx).map(|frame| frame.map(Ok))
        }
    }

    impl Sink<TestFrame> for Socket {
        type Error = std::io::Error;

        fn poll_ready(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.outbound.poll_ready(cx).map_err(std::io::Error::other)
        }

        fn start_send(mut self: Pin<&mut Self>, item: TestFrame) -> Result<(), Self::Error> {
            self.outbound
                .start_send(item)
                .map_err(std::io::Error::other)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Pin::new(&mut self.outbound)
                .poll_flush(cx)
                .map_err(std::io::Error::other)
        }

        fn poll_close(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Pin::new(&mut self.outbound)
                .poll_close(cx)
                .map_err(std::io::Error::other)
        }
    }

    /// Refuses everything it is asked to charge.
    struct Exhausted;

    impl turbomcp_service::RateLimiter for Exhausted {
        fn check(&self, _key: &turbomcp_service::RateKey) -> Result<(), Duration> {
            Err(Duration::from_secs(1))
        }
    }

    type Peer = (
        fmpsc::UnboundedSender<TestFrame>,
        fmpsc::Receiver<TestFrame>,
    );

    fn link() -> (Link<TestFrame, SplitStream<Socket>>, Peer) {
        let (to_link, inbound) = fmpsc::unbounded();
        let (outbound, from_link) = fmpsc::channel(0);
        let link = Link::new(Socket { inbound, outbound }, None)
            .rate_limited(Arc::new(Exhausted), turbomcp_service::RateKey::Global);
        (link, (to_link, from_link))
    }

    fn text(msg: &serde_json::Value) -> TestFrame {
        TestFrame::Text(Bytes::from(msg.to_string()))
    }

    /// A request over the rate limit is answered even when the write queue
    /// is full, which is when the server is busiest: the refusal waits for
    /// room. It was sent with `try_send` and dropped, and the client waited
    /// on that id forever.
    #[tokio::test]
    async fn a_refusal_waits_for_room_rather_than_being_dropped() {
        let (mut link, (to_link, mut from_link)) = link();
        // The far end reads nothing yet: the writer takes what the socket
        // will buffer and blocks, and the queue fills behind it.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while link
            .out
            .try_send(TestFrame::Text(Bytes::from_static(b"{}")))
            .is_ok()
        {}
        to_link
            .unbounded_send(text(&serde_json::json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": "x" }
            })))
            .unwrap();

        // Refused, with no room to say so: `recv` waits, and being dropped
        // while it waits loses nothing.
        let _ = tokio::time::timeout(Duration::from_millis(200), link.recv()).await;
        to_link.unbounded_send(TestFrame::Close).unwrap();

        let reader = tokio::spawn(async move {
            while let Some(frame) = from_link.next().await {
                if let TestFrame::Text(bytes) = frame
                    && let Ok(msg) = serde_json::from_slice::<serde_json::Value>(&bytes)
                    && msg["id"] == 7
                {
                    return Some(msg);
                }
            }
            None
        });
        let closed = tokio::time::timeout(Duration::from_secs(10), link.recv())
            .await
            .expect("the link reads on once the refusal is out");
        assert!(matches!(closed, Ok(None)), "then the close");
        let refusal = tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .expect("the refusal arrives")
            .unwrap()
            .expect("the refusal arrives");
        assert_eq!(refusal["error"]["message"], "rate limit exceeded");
    }

    /// A client's `notifications/cancelled` and `notifications/initialized`
    /// are never dropped for the rate limit: dropping them left a cancelled
    /// call running and a session never initialized.
    #[tokio::test]
    async fn cancellation_and_initialized_are_not_rate_limited() {
        let (mut link, (to_link, _from_link)) = link();
        for method in ["notifications/cancelled", "notifications/initialized"] {
            to_link
                .unbounded_send(text(&serde_json::json!({
                    "jsonrpc": "2.0", "method": method, "params": { "requestId": 1 }
                })))
                .unwrap();
            let msg = tokio::time::timeout(Duration::from_secs(5), link.recv())
                .await
                .expect("delivered")
                .unwrap()
                .expect("delivered");
            assert_eq!(msg.method(), Some(method));
        }
    }

    /// A `close` cut short by its deadline (or cancelled mid-flush) aborts the
    /// writer task rather than leaving it detached on a stalled socket.
    #[tokio::test]
    async fn close_timeout_aborts_stalled_writer() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct StalledSink(Arc<std::sync::atomic::AtomicBool>);
        impl Stream for StalledSink {
            type Item = Result<TestFrame, std::io::Error>;
            fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }
        impl Sink<TestFrame> for StalledSink {
            type Error = std::io::Error;
            fn poll_ready(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Pending
            }
            fn start_send(self: Pin<&mut Self>, _: TestFrame) -> Result<(), Self::Error> {
                Ok(())
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Pending
            }
            fn poll_close(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Pending
            }
        }
        impl Drop for StalledSink {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let link = Link::new(StalledSink(Arc::clone(&dropped)), None);
        let deadline = std::time::Instant::now() + Duration::from_millis(30);
        link.graceful_shutdown(deadline).await.unwrap();
        for _ in 0..100 {
            if dropped.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("the websocket writer task outlived the timed-out close");
    }
}
