//! The WebSocket client transport (feature `websocket-client`, or
//! `websocket` for both roles).
//!
//! Standalone from `reqwest` and `turbomcp-client`: enabling `websocket-client`
//! alone compiles only `tokio-tungstenite` and this module.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::stream::SplitStream;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{
    AUTHORIZATION, CONNECTION, HOST, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
    SEC_WEBSOCKET_VERSION, UPGRADE,
};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use turbomcp_core::{InvalidFrame, JsonRpcMessage};
use turbomcp_service::Transport;

use crate::bearer::{BearerSource, cleartext_remote_uri};
use crate::headers;
use crate::ws_link::{Frame, Keepalive, Link, Read, WsError};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

impl Frame for Message {
    fn text(frame: Bytes) -> Result<Self, WsError> {
        Utf8Bytes::try_from(frame)
            .map(Message::Text)
            .map_err(|_| WsError::Utf8)
    }

    fn ping() -> Self {
        Message::Ping(Bytes::new())
    }

    fn close(code: u16, reason: &'static str) -> Self {
        Message::Close(Some(CloseFrame {
            code: code.into(),
            reason: Utf8Bytes::from_static(reason),
        }))
    }

    fn read(&self) -> Read<'_> {
        match self {
            Message::Text(text) => Read::Data(text.as_bytes()),
            Message::Binary(bytes) => Read::Data(bytes),
            Message::Close(_) => Read::Close,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => Read::Skip,
        }
    }
}

/// Configuration for [`WebSocketClientTransport`].
#[derive(Clone)]
pub struct WebSocketClientConfig {
    connect_timeout: Duration,
    max_message_size: usize,
    max_frame_size: usize,
    keepalive: Option<Keepalive>,
    allow_cleartext_bearer: bool,
    bearer: Option<Arc<dyn BearerSource>>,
}

impl core::fmt::Debug for WebSocketClientConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebSocketClientConfig")
            .field("connect_timeout", &self.connect_timeout)
            .field("max_message_size", &self.max_message_size)
            .field("max_frame_size", &self.max_frame_size)
            .field("keepalive", &self.keepalive.is_some())
            .field("allow_cleartext_bearer", &self.allow_cleartext_bearer)
            .field("bearer", &self.bearer.is_some())
            .finish()
    }
}

impl Default for WebSocketClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: CONNECT_TIMEOUT,
            max_message_size: 64 * 1024 * 1024,
            max_frame_size: 16 * 1024 * 1024,
            keepalive: Some(DEFAULT_KEEPALIVE),
            allow_cleartext_bearer: false,
            bearer: None,
        }
    }
}

impl WebSocketClientConfig {
    /// Default configuration: 30 s connect timeout, 64 MiB max message, 16 MiB
    /// max frame, 30 s keepalive ping (2 missed pings close), and cleartext
    /// bearer tokens refused to non-loopback `ws://` hosts.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the connect + TLS + upgrade deadline (default 30 s).
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set the maximum WebSocket message size in bytes (default 64 MiB).
    #[must_use]
    pub fn with_max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes.max(1024);
        self
    }

    /// Set the maximum single WebSocket frame size in bytes (default 16 MiB).
    #[must_use]
    pub fn with_max_frame_size(mut self, bytes: usize) -> Self {
        self.max_frame_size = bytes.max(1024);
        self
    }

    /// Attach a [`BearerSource`] whose token is placed on the upgrade request's
    /// `Authorization: Bearer` header.
    #[must_use]
    pub fn with_bearer_source(mut self, source: Arc<dyn BearerSource>) -> Self {
        self.bearer = Some(source);
        self
    }

    /// Permit sending an `Authorization` header over cleartext `ws://` to a
    /// non-loopback host (disabled by default).
    #[must_use]
    pub fn with_cleartext_bearer_allowed(mut self) -> Self {
        self.allow_cleartext_bearer = true;
        self
    }

    /// Configure keepalive pings (`None` disables keepalive).
    #[must_use]
    pub fn with_keepalive(
        mut self,
        interval: Option<Duration>,
        max_idle_pings: Option<u32>,
    ) -> Self {
        self.keepalive = interval.map(|interval| Keepalive {
            interval,
            max_idle_pings,
        });
        self
    }

    fn tungstenite_config(&self) -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        let mut cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        cfg.max_message_size = Some(self.max_message_size);
        cfg.max_frame_size = Some(self.max_frame_size);
        cfg
    }
}

/// A WebSocket connection to an MCP server, for `turbomcp-client`'s `Client`.
///
/// Asks for the `mcp` subprotocol, which the official SDKs' servers (and this
/// crate's) select.
pub struct WebSocketClientTransport {
    link: Link<Message, SplitStream<Socket>>,
}

impl core::fmt::Debug for WebSocketClientTransport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebSocketClientTransport")
            .finish_non_exhaustive()
    }
}

/// How long connecting (TCP, TLS and the upgrade) may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The default keepalive: a ping after 30 s without inbound traffic, and the
/// connection given up after two go unanswered, so a half-open socket (a NAT
/// that forgot it) is noticed within about 90 s rather than never.
const DEFAULT_KEEPALIVE: Keepalive = Keepalive {
    interval: Duration::from_secs(30),
    max_idle_pings: Some(2),
};

/// `connecting` within `timeout`.
async fn within_deadline<T>(
    timeout: Duration,
    connecting: impl Future<Output = Result<T, tokio_tungstenite::tungstenite::Error>>,
) -> Result<T, WsError> {
    match tokio::time::timeout(timeout, connecting).await {
        Ok(connected) => connected.map_err(|e| WsError::Socket(Box::new(e))),
        Err(_) => Err(WsError::Socket(
            format!("connecting took longer than {timeout:?}").into(),
        )),
    }
}

/// Inspect the server's HTTP 101 upgrade response: if it explicitly selected a
/// `Sec-WebSocket-Protocol` other than `mcp`, refuse the mismatch rather than
/// silently speaking the wrong wire format.
fn inspect_upgrade_response(
    response: &tokio_tungstenite::tungstenite::handshake::client::Response,
) -> Result<(), WsError> {
    if let Some(proto) = response.headers().get(SEC_WEBSOCKET_PROTOCOL) {
        let selected = proto.to_str().unwrap_or("");
        if !selected.eq_ignore_ascii_case("mcp") {
            return Err(WsError::Socket(
                format!("server selected unexpected WebSocket subprotocol `{selected}`").into(),
            ));
        }
    }
    Ok(())
}

impl WebSocketClientTransport {
    /// Connect with `request`: a `GET` to the `ws://` or `wss://` URL,
    /// carrying headers of your own (an `Authorization` bearer, a tenant
    /// header). The WebSocket handshake headers it lacks are filled in. For a
    /// URL alone, [`connect_websocket`] is shorter. Gives up after 30 s.
    ///
    /// # Errors
    /// [`WsError::Socket`] if the connection or the handshake fails, times out,
    /// or attempts to send an `Authorization` header over cleartext `ws://` to
    /// a non-loopback host.
    pub async fn connect(request: http::Request<()>) -> Result<Self, WsError> {
        Self::connect_with_config(request, WebSocketClientConfig::default()).await
    }

    /// Connect with `request` and explicit [`WebSocketClientConfig`].
    ///
    /// # Errors
    /// [`WsError::Socket`] if the connection or upgrade fails.
    pub async fn connect_with_config(
        mut request: http::Request<()>,
        config: WebSocketClientConfig,
    ) -> Result<Self, WsError> {
        attach_bearer(&mut request, config.bearer.as_deref()).await?;
        let (request, network) = prepare(request, config.allow_cleartext_bearer)?;
        let (socket, response) = within_deadline(
            config.connect_timeout,
            tokio_tungstenite::connect_async_with_config(
                request,
                Some(config.tungstenite_config()),
                false,
            ),
        )
        .await?;
        inspect_upgrade_response(&response)?;
        Ok(Self {
            link: Link::new(socket, config.keepalive).with_network(network),
        })
    }

    /// Connect with `request` over `stream`, a TCP connection to the server
    /// you opened yourself (TLS is negotiated on it for `wss://`): for an
    /// address chosen under a policy of your own, such as one a network
    /// policy resolved and checked, so the name can't be rebound between the
    /// check and the connect.
    ///
    /// # Errors
    /// [`WsError::Socket`] if the handshake fails or takes over 30 s.
    pub async fn connect_over(
        request: http::Request<()>,
        stream: tokio::net::TcpStream,
    ) -> Result<Self, WsError> {
        Self::connect_over_with_config(request, stream, WebSocketClientConfig::default()).await
    }

    /// Connect with `request` over `stream` using explicit [`WebSocketClientConfig`].
    ///
    /// # Errors
    /// [`WsError::Socket`] if the handshake fails or times out.
    pub async fn connect_over_with_config(
        mut request: http::Request<()>,
        stream: tokio::net::TcpStream,
        config: WebSocketClientConfig,
    ) -> Result<Self, WsError> {
        attach_bearer(&mut request, config.bearer.as_deref()).await?;
        let (request, network) = prepare(request, config.allow_cleartext_bearer)?;
        let (socket, response) = within_deadline(
            config.connect_timeout,
            tokio_tungstenite::client_async_tls_with_config(
                request,
                stream,
                Some(config.tungstenite_config()),
                None,
            ),
        )
        .await?;
        inspect_upgrade_response(&response)?;
        Ok(Self {
            link: Link::new(socket, config.keepalive).with_network(network),
        })
    }

    /// Ping the server after `interval` without inbound traffic, and give up
    /// after `max_idle_pings` unanswered pings (`None` pings forever). By
    /// default a ping goes after 30 s, and two unanswered end the connection.
    #[must_use]
    pub fn with_keepalive(mut self, interval: Duration, max_idle_pings: Option<u32>) -> Self {
        self.link.set_keepalive(Some(Keepalive {
            interval,
            max_idle_pings,
        }));
        self
    }

    /// Send no keepalive pings.
    #[must_use]
    pub fn without_keepalive(mut self) -> Self {
        self.link.set_keepalive(None);
        self
    }
}

async fn attach_bearer(
    request: &mut http::Request<()>,
    source: Option<&dyn BearerSource>,
) -> Result<(), WsError> {
    let Some(source) = source else {
        return Ok(());
    };
    let uri = request.uri().to_string();
    let http_url = if let Some(rest) = uri.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = uri.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        uri
    };
    if let Some(auth) = source.authorize_request("GET", &http_url).await {
        let mut value = HeaderValue::from_str(auth.authorization.as_str())
            .map_err(|e| WsError::Socket(Box::new(e)))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
        if let Some(proof) = auth.dpop_proof {
            let mut dpop =
                HeaderValue::from_str(proof.as_str()).map_err(|e| WsError::Socket(Box::new(e)))?;
            dpop.set_sensitive(true);
            request.headers_mut().insert(headers::DPOP, dpop);
        }
    }
    Ok(())
}

/// The request with the `mcp` subprotocol asked for, and what it says about
/// the peer.
fn prepare(
    mut request: http::Request<()>,
    allow_cleartext_bearer: bool,
) -> Result<
    (
        tokio_tungstenite::tungstenite::handshake::client::Request,
        turbomcp_service::NetworkFacts,
    ),
    WsError,
> {
    // A scheme is case-insensitive (RFC 3986 §3.1), but the socket library
    // speaks only `ws` and `wss`, and the default port below is read from it.
    if let Some(scheme) = request.uri().scheme_str()
        && scheme != scheme.to_ascii_lowercase()
        && matches!(scheme.to_ascii_lowercase().as_str(), "ws" | "wss")
    {
        let lower = scheme.to_ascii_lowercase();
        let mut parts = request.uri().clone().into_parts();
        parts.scheme = Some(
            lower
                .parse()
                .map_err(|e: http::uri::InvalidUri| WsError::Socket(Box::new(e)))?,
        );
        *request.uri_mut() =
            http::Uri::from_parts(parts).map_err(|e| WsError::Socket(Box::new(e)))?;
    }
    if !allow_cleartext_bearer
        && request.headers().contains_key(AUTHORIZATION)
        && let Some(host) = cleartext_remote_uri(request.uri())
    {
        return Err(WsError::Socket(
            format!(
                "refusing to send Authorization header over cleartext ws:// to {host}: \
                 use wss://, or WebSocketClientConfig::with_cleartext_bearer_allowed()"
            )
            .into(),
        ));
    }
    // The caller's request carries what it needs to say; fill in the
    // handshake headers it lacks rather than fail the upgrade.
    let host = request.uri().authority().map(|authority| {
        authority
            .as_str()
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .to_owned()
    });
    let headers = request.headers_mut();
    if let Some(host) = host.and_then(|h| HeaderValue::from_str(&h).ok()) {
        headers.entry(HOST).or_insert(host);
    }
    headers
        .entry(CONNECTION)
        .or_insert(HeaderValue::from_static("Upgrade"));
    headers
        .entry(UPGRADE)
        .or_insert(HeaderValue::from_static("websocket"));
    headers
        .entry(SEC_WEBSOCKET_VERSION)
        .or_insert(HeaderValue::from_static("13"));
    if !headers.contains_key(SEC_WEBSOCKET_KEY) {
        let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
        if let Ok(key) = HeaderValue::from_str(&key) {
            headers.insert(SEC_WEBSOCKET_KEY, key);
        }
    }
    headers
        .entry(SEC_WEBSOCKET_PROTOCOL)
        .or_insert(HeaderValue::from_static("mcp"));
    let uri = request.uri();
    let mut network = turbomcp_service::NetworkFacts::websocket();
    if let Some(host) = uri.host() {
        let port = uri.port_u16().or(match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        });
        network = network.with_peer(host, port);
    }
    Ok((request, network))
}

/// Connect to a WebSocket MCP server at `url` (`ws://…` or `wss://…`).
///
/// # Errors
/// [`WsError::Socket`] if the connection or the handshake fails.
pub async fn connect_websocket(url: &str) -> Result<WebSocketClientTransport, WsError> {
    let request = http::Request::get(url)
        .body(())
        .map_err(|e| WsError::Socket(Box::new(e)))?;
    WebSocketClientTransport::connect(request).await
}

impl Transport for WebSocketClientTransport {
    type Error = WsError;

    /// One principal: a WebSocket authenticates once, at its upgrade.
    fn capabilities(&self) -> turbomcp_service::TransportCapabilities {
        self.link.capabilities()
    }

    fn invalid_frame(error: WsError) -> Result<InvalidFrame, WsError> {
        <Link<Message, SplitStream<Socket>> as Transport>::invalid_frame(error)
    }

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), WsError> {
        self.link.send(msg).await
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, WsError> {
        self.link.recv().await
    }

    async fn close(self) -> Result<(), WsError> {
        self.link.close().await
    }

    async fn graceful_shutdown(self, deadline: std::time::Instant) -> Result<(), WsError> {
        self.link.graceful_shutdown(deadline).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use turbomcp_core::JsonRpcNotification;
    use turbomcp_service::Transport;

    use crate::ws_link::{Keepalive, Link};

    #[test]
    fn an_uppercase_scheme_connects_as_its_lowercase() {
        let (request, network) = super::prepare(
            http::Request::get("WSS://mcp.example.com/ws")
                .body(())
                .unwrap(),
            false,
        )
        .expect("prepared");
        assert_eq!(request.uri().scheme_str(), Some("wss"));
        assert_eq!(request.uri().host(), Some("mcp.example.com"));
        assert_eq!(request.uri().path(), "/ws");
        assert_eq!(network.peer_address.as_deref(), Some("mcp.example.com"));
        assert_eq!(network.peer_port, Some(443));
        let (request, _) = super::prepare(
            http::Request::get("Ws://127.0.0.1:9/ws").body(()).unwrap(),
            false,
        )
        .expect("prepared");
        assert_eq!(request.uri().scheme_str(), Some("ws"));
    }

    #[test]
    fn cleartext_bearer_on_remote_ws_is_refused() {
        let req = http::Request::get("ws://mcp.example.com/ws")
            .header(http::header::AUTHORIZATION, "Bearer secret")
            .body(())
            .unwrap();
        assert!(super::prepare(req, false).is_err());

        let req = http::Request::get("ws://mcp.example.com/ws")
            .header(http::header::AUTHORIZATION, "Bearer secret")
            .body(())
            .unwrap();
        assert!(super::prepare(req, true).is_ok());

        let req = http::Request::get("ws://127.0.0.1:8080/ws")
            .header(http::header::AUTHORIZATION, "Bearer secret")
            .body(())
            .unwrap();
        assert!(super::prepare(req, false).is_ok());
    }

    #[tokio::test]
    async fn outbound_traffic_does_not_reset_the_keepalive() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let _peer = WebSocketStream::from_raw_socket(theirs, Role::Server, None).await;
        let socket = WebSocketStream::from_raw_socket(ours, Role::Client, None).await;
        let mut link = Link::new(
            socket,
            Some(Keepalive {
                interval: Duration::from_millis(50),
                max_idle_pings: Some(2),
            }),
        );

        let reaped = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    received = link.recv() => break received,
                    () = tokio::time::sleep(Duration::from_millis(20)) => {
                        let note = JsonRpcNotification::new("notifications/progress", None);
                        link.send(note.into()).await.expect("write");
                    }
                }
            }
        })
        .await
        .expect("the silent peer is reaped despite the outbound traffic");
        assert!(reaped.expect("clean end").is_none());
    }
}
