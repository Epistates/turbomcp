//! A response body that holds something until it has been sent.

use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body;
use bytes::Bytes;
use http_body::{Frame, SizeHint};

/// `inner`, holding `held` until the body is done with: sent to its end, or
/// dropped with the connection.
///
/// It forwards the size hint and end-of-stream, so a JSON response keeps its
/// `Content-Length` (re-streaming the body lost it, and every response went
/// out chunked).
pub(super) struct Holding<G> {
    inner: Body,
    _held: G,
}

impl<G: Send + Unpin + 'static> Holding<G> {
    /// `body`, holding `held` while it is sent.
    pub(super) fn body(body: Body, held: G) -> Body {
        Body::new(Self {
            inner: body,
            _held: held,
        })
    }
}

impl<G: Unpin> http_body::Body for Holding<G> {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
