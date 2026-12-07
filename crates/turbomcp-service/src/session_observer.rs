//! Watching stateful sessions start and end: where per-session state is set
//! up and torn down, and the seam a session-duration metric
//! (`turbomcp-telemetry`'s `mcp.server.session.duration`) plugs into.

use std::time::Duration;

use turbomcp_core::{Implementation, ProtocolVersion};

/// A stateful session that has just started (its `initialize` answered).
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct StartedSession<'a> {
    /// The session's id (`Mcp-Session-Id` on HTTP).
    pub id: &'a str,
    /// The revision negotiated.
    pub protocol_version: &'a ProtocolVersion,
    /// Who the client said it is.
    pub client_info: &'a Implementation,
}

impl<'a> StartedSession<'a> {
    /// Session `id` on `protocol_version`, with `client_info`.
    #[must_use]
    pub fn new(
        id: &'a str,
        protocol_version: &'a ProtocolVersion,
        client_info: &'a Implementation,
    ) -> Self {
        Self {
            id,
            protocol_version,
            client_info,
        }
    }
}

/// How a stateful session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionEndReason {
    /// The client ended it (Streamable HTTP's `DELETE`).
    Terminated,
    /// Its connection closed (a stdio or WebSocket session).
    Closed,
    /// It sat idle past the store's timeout.
    Expired,
    /// Its connection failed: a transport error (or the service's own
    /// readiness error) ended it, not the peer closing its end (a stdio or
    /// WebSocket session).
    Failed,
}

/// Set by the serve driver when the connection a request arrived on ends in
/// failure rather than closing cleanly, before the connection's service is
/// dropped: a session tied to the connection then ends as
/// [`SessionEndReason::Failed`]. Clones share the one flag.
#[derive(Clone, Debug, Default)]
pub struct ConnectionFailed(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl ConnectionFailed {
    /// Record that the connection failed.
    pub fn set(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether the connection failed.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// A stateful session that has ended.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct EndedSession<'a> {
    /// The session's id (`Mcp-Session-Id` on HTTP).
    pub id: &'a str,
    /// From `initialize` to the end.
    pub duration: Duration,
    /// The revision the session spoke.
    pub protocol_version: &'a ProtocolVersion,
    /// How it ended.
    pub reason: SessionEndReason,
    /// `network.protocol.name` of the connection that opened it (`http`,
    /// `websocket`), when it had one.
    pub network_protocol_name: Option<&'a str>,
}

impl<'a> EndedSession<'a> {
    /// Session `id` on `protocol_version`, which lived `duration` and ended
    /// for `reason`.
    #[must_use]
    pub fn new(
        id: &'a str,
        duration: Duration,
        protocol_version: &'a ProtocolVersion,
        reason: SessionEndReason,
    ) -> Self {
        Self {
            id,
            duration,
            protocol_version,
            reason,
            network_protocol_name: None,
        }
    }

    /// The `network.protocol.name` of the connection that opened it.
    #[must_use]
    pub fn with_network_protocol_name(mut self, name: Option<&'a str>) -> Self {
        self.network_protocol_name = name;
        self
    }
}

/// Told when each stateful (`2025-06-18`/`2025-11-25`) session starts and
/// ends. `2026-07-28` is stateless: it has no sessions.
pub trait SessionObserver: Send + Sync + 'static {
    /// `session` started. Called on the task that answered its handshake:
    /// keep it quick. The default does nothing.
    fn session_started(&self, session: &StartedSession<'_>) {
        let _ = session;
    }

    /// `session` ended. Called on the task that ended it: keep it quick.
    fn session_ended(&self, session: &EndedSession<'_>);
}
