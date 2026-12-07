//! The session-termination seam.
//!
//! The `2025-11-25` Streamable HTTP transport lets a client end a session with
//! an HTTP `DELETE` (spec §Session Management). The session table lives in the
//! server layer (`turbomcp-server`), which the HTTP transport doesn't depend
//! on — so, like [auth](crate::HttpAuthenticator), termination crosses the
//! boundary through a small `service`-level trait the server implements and the
//! transport holds behind `Arc<dyn …>`.

use std::future::Future;
use std::pin::Pin;

use turbomcp_core::{Extensions, ProtocolVersion, SessionId};

use crate::ProtocolError;

/// Boxed future returned by [`SessionTerminator::terminate`] and
/// [`owns`](SessionTerminator::owns) (keeps the trait dyn-compatible). `Err` is
/// the session store failing, which the transport answers `503`, not as the
/// session being gone.
pub type TerminateFuture<'a> =
    Pin<Box<dyn Future<Output = Result<bool, ProtocolError>> + Send + 'a>>;

/// Boxed future returned by [`SessionTerminator::admit`]: `None` when the
/// request may not use the session (it doesn't exist, or the caller doesn't
/// own it). `Err` is the session store failing.
pub type SessionAdmitFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<SessionView>, ProtocolError>> + Send + 'a>>;

/// What a transport learns about a session when it admits a request on it.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SessionView {
    /// The revision the session negotiated at `initialize`, if it is known.
    ///
    /// The transports spec has the server fall back to assuming a version
    /// only when it "has no other way to identify the version — for example,
    /// by relying on the protocol version negotiated during initialization".
    /// A live session *is* that other way, and it outranks the header: the
    /// handshake is what the two ends agreed on.
    pub version: Option<ProtocolVersion>,
    /// What the server wants the request to carry about the session, opaque
    /// to the transport, which attaches it to the request: what the server
    /// read to admit it, so the request needn't read it again.
    pub extensions: Extensions,
}

impl SessionView {
    /// A session that negotiated `version`, if it is known.
    #[must_use]
    pub fn new(version: Option<ProtocolVersion>) -> Self {
        Self {
            version,
            extensions: Extensions::new(),
        }
    }
}

/// Terminates a server session by id (backs HTTP `DELETE`). Implemented by the
/// dispatcher (it drops the session state *and* its subscription routes);
/// obtained from `VersionDispatcher::session_terminator`.
pub trait SessionTerminator: Send + Sync {
    /// Terminate the session `session_id`. Returns whether it existed (the
    /// transport answers `204` vs `404` accordingly). Async because the
    /// session state may live in an external backend.
    fn terminate<'a>(
        &'a self,
        session_id: &'a SessionId,
        owner: Option<&'a str>,
    ) -> TerminateFuture<'a>;

    /// Check session ownership without changing it. Implementations must match
    /// anonymous sessions only to anonymous callers. A match is the owner's
    /// own request (a `GET` stream may check nothing else), so it should keep
    /// the session alive; a mismatch must not.
    fn owns<'a>(&'a self, session_id: &'a SessionId, owner: Option<&'a str>)
    -> TerminateFuture<'a>;

    /// Admit a request `owner` sent on `session_id`, as [`owns`](Self::owns)
    /// does (a match keeps the session alive, a mismatch must not), and say
    /// what the request should know of the session.
    ///
    /// A transport calls this for each request on a session, in place of
    /// separate ownership and version lookups: with a store across the
    /// network, each lookup is a round trip.
    ///
    /// Defaults to [`owns`](Self::owns), knowing nothing more of the
    /// session, which leaves the request's header as the only sign of its
    /// revision.
    fn admit<'a>(
        &'a self,
        session_id: &'a SessionId,
        owner: Option<&'a str>,
    ) -> SessionAdmitFuture<'a> {
        Box::pin(async move {
            Ok(self
                .owns(session_id, owner)
                .await?
                .then(SessionView::default))
        })
    }
}
