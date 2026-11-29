//! The WebSocket client transport (features `client` + `websocket`).

use std::time::Duration;

use bytes::Bytes;
use futures::stream::SplitStream;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{
    CONNECTION, HOST, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use turbomcp_core::{InvalidFrame, JsonRpcMessage};
use turbomcp_service::Transport;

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

/// `connecting` within [`CONNECT_TIMEOUT`].
async fn within_deadline<T>(
    connecting: impl Future<Output = Result<T, tokio_tungstenite::tungstenite::Error>>,
) -> Result<T, WsError> {
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(connected) => connected.map_err(|e| WsError::Socket(Box::new(e))),
        Err(_) => Err(WsError::Socket(
            format!("connecting took longer than {CONNECT_TIMEOUT:?}").into(),
        )),
    }
}

/// Bounded WebSocket message/frame configuration matching the HTTP client's
/// 64 MiB message budget instead of relying on library defaults.
fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut cfg = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    cfg.max_message_size = Some(64 * 1024 * 1024);
    cfg.max_frame_size = Some(16 * 1024 * 1024);
    cfg
}

impl WebSocketClientTransport {
    /// Connect with `request`: a `GET` to the `ws://` or `wss://` URL,
    /// carrying headers of your own (an `Authorization` bearer, a tenant
    /// header). The WebSocket handshake headers it lacks are filled in. For a
    /// URL alone, [`connect_websocket`] is shorter. Gives up after 30 s.
    ///
    /// # Errors
    /// [`WsError::Socket`] if the connection or the handshake fails or times
    /// out.
    pub async fn connect(request: http::Request<()>) -> Result<Self, WsError> {
        let (request, network) = prepare(request)?;
        let (socket, _response) = within_deadline(tokio_tungstenite::connect_async_with_config(
            request,
            Some(ws_config()),
            false,
        ))
        .await?;
        Ok(Self {
            link: Link::new(socket, Some(DEFAULT_KEEPALIVE)).with_network(network),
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
        let (request, network) = prepare(request)?;
        let (socket, _response) = within_deadline(tokio_tungstenite::client_async_tls_with_config(
            request,
            stream,
            Some(ws_config()),
            None,
        ))
        .await?;
        Ok(Self {
            link: Link::new(socket, Some(DEFAULT_KEEPALIVE)).with_network(network),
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

/// The request with the `mcp` subprotocol asked for, and what it says about
/// the peer.
fn prepare(
    mut request: http::Request<()>,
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
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use turbomcp_core::JsonRpcNotification;
    use turbomcp_service::Transport;

    use crate::ws_link::{Keepalive, Link};

    /// A URL's scheme is case-insensitive (RFC 3986 §3.1), but the socket
    /// library speaks only `ws` and `wss`, and the default port is read from
    /// the scheme too: `WSS://host` couldn't connect at all.
    #[test]
    fn an_uppercase_scheme_connects_as_its_lowercase() {
        let (request, network) = super::prepare(
            http::Request::get("WSS://mcp.example.com/ws")
                .body(())
                .unwrap(),
        )
        .expect("prepared");
        assert_eq!(request.uri().scheme_str(), Some("wss"));
        assert_eq!(request.uri().host(), Some("mcp.example.com"));
        assert_eq!(request.uri().path(), "/ws");
        assert_eq!(network.peer_address.as_deref(), Some("mcp.example.com"));
        assert_eq!(network.peer_port, Some(443));
        let (request, _) =
            super::prepare(http::Request::get("Ws://127.0.0.1:9/ws").body(()).unwrap())
                .expect("prepared");
        assert_eq!(request.uri().scheme_str(), Some("ws"));
    }

    /// Steady outbound traffic must not keep a dead peer alive. The drivers
    /// drop `recv` every time a write wins the race, and the keepalive used to
    /// keep its count in that future, so writing every 20ms to a peer that
    /// never answered meant it was never probed, let alone reaped.
    #[tokio::test]
    async fn outbound_traffic_does_not_reset_the_keepalive() {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        // The peer is never read, so it never answers a ping.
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
