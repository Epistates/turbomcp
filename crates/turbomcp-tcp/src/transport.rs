//! TCP transport implementation for MCP

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinSet;
use tokio_util::codec::Framed;
use tracing::{debug, error, info, warn};
use turbomcp_transport_traits::codec::{BoundedLines, Line};

use turbomcp_protocol::MessageId;
use turbomcp_transport_traits::{
    AtomicMetrics, Transport, TransportCapabilities, TransportError, TransportMessage,
    TransportMetrics, TransportResult, TransportState, TransportType,
};

/// Default cap on one newline-delimited message, in bytes.
///
/// Matches the server's `DEFAULT_MAX_MESSAGE_SIZE`: a client that accepted
/// less than its server may send would drop legal responses.
const DEFAULT_MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;

/// TCP transport implementation
pub struct TcpTransport {
    /// Local address to bind to
    bind_addr: SocketAddr,
    /// Remote address to connect to (for client mode)
    remote_addr: Option<SocketAddr>,
    /// Message sender for incoming messages (tokio mutex - crosses await)
    sender: Arc<tokio::sync::Mutex<Option<mpsc::Sender<TransportMessage>>>>,
    /// Message receiver for incoming messages (tokio mutex - crosses await)
    receiver: Arc<tokio::sync::Mutex<Option<mpsc::Receiver<TransportMessage>>>>,
    /// Active connections map: connection ID -> outgoing message sender (std mutex - short-lived)
    connections: Arc<Mutex<HashMap<String, mpsc::Sender<String>>>>,
    /// Transport capabilities (immutable)
    capabilities: TransportCapabilities,
    /// Current state (std mutex - short-lived)
    state: Arc<Mutex<TransportState>>,
    /// Transport metrics (lock-free atomic)
    metrics: Arc<AtomicMetrics>,
    /// ✅ Task lifecycle management
    task_handles: Arc<tokio::sync::Mutex<JoinSet<()>>>,
    /// ✅ Shutdown signal broadcaster
    shutdown_tx: broadcast::Sender<()>,
    /// Maximum concurrent connections (DoS prevention)
    max_connections: usize,
    /// Idle connection timeout (zombie connection prevention)
    idle_timeout: std::time::Duration,
    /// Strict mode: disconnect on invalid JSON (default: false, log and continue).
    /// A connection whose first line isn't JSON is closed either way.
    strict_mode: bool,
    /// Longest newline-delimited message accepted, in bytes
    max_message_size: usize,
}

// Manual Debug implementation since broadcast::Sender doesn't implement Debug
impl std::fmt::Debug for TcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpTransport")
            .field("bind_addr", &self.bind_addr)
            .field("remote_addr", &self.remote_addr)
            .field("capabilities", &self.capabilities)
            .field("state", &self.state)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl TcpTransport {
    /// Create a new TCP transport for server mode
    #[must_use]
    pub fn new_server(bind_addr: SocketAddr) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        Self {
            bind_addr,
            remote_addr: None,
            sender: Arc::new(tokio::sync::Mutex::new(None)),
            receiver: Arc::new(tokio::sync::Mutex::new(None)),
            connections: Arc::new(Mutex::new(HashMap::new())),
            capabilities: TransportCapabilities {
                supports_bidirectional: true,
                supports_streaming: true,
                max_message_size: Some(DEFAULT_MAX_MESSAGE_SIZE),
                ..Default::default()
            },
            state: Arc::new(Mutex::new(TransportState::Disconnected)),
            metrics: Arc::new(AtomicMetrics::default()),
            task_handles: Arc::new(tokio::sync::Mutex::new(JoinSet::new())),
            shutdown_tx,
            max_connections: 256,
            idle_timeout: std::time::Duration::from_secs(300),
            strict_mode: false,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        }
    }

    /// Create a new TCP transport for client mode
    #[must_use]
    pub fn new_client(bind_addr: SocketAddr, remote_addr: SocketAddr) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        Self {
            bind_addr,
            remote_addr: Some(remote_addr),
            sender: Arc::new(tokio::sync::Mutex::new(None)),
            receiver: Arc::new(tokio::sync::Mutex::new(None)),
            connections: Arc::new(Mutex::new(HashMap::new())),
            capabilities: TransportCapabilities {
                supports_bidirectional: true,
                supports_streaming: true,
                max_message_size: Some(DEFAULT_MAX_MESSAGE_SIZE),
                ..Default::default()
            },
            state: Arc::new(Mutex::new(TransportState::Disconnected)),
            metrics: Arc::new(AtomicMetrics::default()),
            task_handles: Arc::new(tokio::sync::Mutex::new(JoinSet::new())),
            shutdown_tx,
            max_connections: 256,
            idle_timeout: std::time::Duration::from_secs(300),
            strict_mode: false,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        }
    }

    /// Start TCP server
    async fn start_server(&self) -> TransportResult<()> {
        info!("Starting TCP server on {}", self.bind_addr);
        *self.state.lock() = TransportState::Connecting;

        let listener = TcpListener::bind(self.bind_addr).await.map_err(|e| {
            *self.state.lock() = TransportState::Failed {
                reason: format!("Failed to bind TCP listener: {e}"),
            };
            TransportError::ConnectionFailed(format!("Failed to bind TCP listener: {e}"))
        })?;

        let (tx, rx) = mpsc::channel(1000); // Bounded channel for backpressure control
        *self.sender.lock().await = Some(tx.clone());
        *self.receiver.lock().await = Some(rx);
        *self.state.lock() = TransportState::Connected;

        // ✅ Accept connections in background with proper task tracking
        let connections = self.connections.clone();
        let task_handles = Arc::clone(&self.task_handles);
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let max_connections = self.max_connections;
        let idle_timeout = self.idle_timeout;
        let strict_mode = self.strict_mode;
        let max_message_size = self.max_message_size;

        // Spawn accept loop and store handle
        task_handles.lock().await.spawn(async move {
            // Inner JoinSet for connection handlers
            let mut connection_tasks = JoinSet::new();

            loop {
                tokio::select! {
                    // ✅ Listen for shutdown signal
                    _ = shutdown_rx.recv() => {
                        info!("TCP accept loop received shutdown signal");
                        break;
                    }

                    // Accept new connections
                    result = listener.accept() => {
                        match result {
                            Ok((stream, addr)) => {
                                // Check connection limit before accepting
                                if connections.lock().len() >= max_connections {
                                    warn!("TCP server at connection limit ({}), rejecting connection from {}", max_connections, addr);
                                    drop(stream);
                                    continue;
                                }

                                // MCP messages are typically small (request/response
                                // JSON) and latency-sensitive. Disable Nagle so each
                                // frame goes out immediately rather than waiting up to
                                // 200 ms for coalescing. Errors here are non-fatal.
                                if let Err(e) = stream.set_nodelay(true) {
                                    debug!(error = %e, addr = %addr, "set_nodelay failed");
                                }

                                info!("Accepted TCP connection from {}", addr);
                                let incoming_sender = tx.clone();
                                let connections_ref = connections.clone();

                                // Generate UUID-based connection ID (NAT-safe)
                                let conn_id = format!("tcp-{}-{}", addr, uuid::Uuid::new_v4());
                                // Registered here, not in the handler task, so the
                                // connection limit above counts it immediately.
                                let outgoing = register_connection(&connections, &conn_id);

                                // ✅ Handle connection in separate task and store handle
                                connection_tasks.spawn(async move {
                                    if let Err(e) = handle_tcp_connection_framed(
                                        stream,
                                        addr,
                                        conn_id,
                                        incoming_sender,
                                        outgoing,
                                        connections_ref,
                                        idle_timeout,
                                        strict_mode,
                                        max_message_size,
                                    )
                                    .await
                                    {
                                        error!("TCP connection handler failed for {}: {}", addr, e);
                                    }
                                });
                            }
                            Err(e) => {
                                error!("Failed to accept TCP connection: {}", e);
                                break;
                            }
                        }
                    }
                }
            }

            // ✅ Gracefully shutdown all connection handlers
            info!(
                "Shutting down {} active TCP connections",
                connection_tasks.len()
            );
            connection_tasks.shutdown().await;
            info!("TCP accept loop shutdown complete");
        });

        Ok(())
    }

    /// Connect to TCP server
    async fn connect_client(&self) -> TransportResult<()> {
        let remote_addr = self.remote_addr.ok_or_else(|| {
            TransportError::ConfigurationError("No remote address set for client".into())
        })?;

        info!("Connecting to TCP server at {}", remote_addr);
        *self.state.lock() = TransportState::Connecting;

        let stream = TcpStream::connect(remote_addr).await.map_err(|e| {
            *self.state.lock() = TransportState::Failed {
                reason: format!("Failed to connect: {e}"),
            };
            TransportError::ConnectionFailed(format!("Failed to connect: {e}"))
        })?;

        // Same rationale as the server-side accept path: small, latency-sensitive
        // MCP frames don't benefit from Nagle's coalescing. Errors are non-fatal.
        if let Err(e) = stream.set_nodelay(true) {
            debug!(error = %e, addr = %remote_addr, "set_nodelay failed on client connect");
        }

        let (tx, rx) = mpsc::channel(1000); // Bounded channel for backpressure control
        *self.sender.lock().await = Some(tx.clone());
        *self.receiver.lock().await = Some(rx);
        *self.state.lock() = TransportState::Connected;

        // Handle connection with proper task tracking
        let connections = self.connections.clone();
        let task_handles = Arc::clone(&self.task_handles);
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let idle_timeout = self.idle_timeout;
        let strict_mode = self.strict_mode;
        let max_message_size = self.max_message_size;

        // Generate UUID-based connection ID for client
        let conn_id = format!("tcp-client-{}-{}", remote_addr, uuid::Uuid::new_v4());
        // Registered before `connect` returns: a `send` straight after it
        // (the client's `initialize`) used to find no connection, because the
        // handler task that registered it had not run yet.
        let outgoing = register_connection(&connections, &conn_id);

        task_handles.lock().await.spawn(async move {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("TCP client connection received shutdown signal");
                }
                result = handle_tcp_connection_framed(stream, remote_addr, conn_id, tx, outgoing, connections, idle_timeout, strict_mode, max_message_size) => {
                    if let Err(e) = result {
                        error!("TCP client connection handler failed: {}", e);
                    }
                }
            }
        });

        Ok(())
    }
}

/// Add a connection to the send map under `conn_id` and return the receiving
/// end of its outgoing channel, for [`handle_tcp_connection_framed`] to drain.
///
/// Callers do this before spawning the handler, so a connection can be sent to
/// (and is counted against the connection limit) as soon as `connect` or
/// `accept` returns, rather than whenever its handler task first runs.
fn register_connection(
    connections: &Mutex<HashMap<String, mpsc::Sender<String>>>,
    conn_id: &str,
) -> mpsc::Receiver<String> {
    // Bounded for backpressure.
    let (outgoing_sender, outgoing_receiver) = mpsc::channel::<String>(100);
    connections
        .lock()
        .insert(conn_id.to_string(), outgoing_sender);
    outgoing_receiver
}

/// Log the end of a connection whose first line wasn't JSON.
fn refuse_non_json_peer(addr: SocketAddr, conn_id: &str) {
    warn!(
        "Closing TCP connection from {} (ID: {}): its first line isn't JSON (an HTTP request, say)",
        addr, conn_id
    );
}

/// Handle a TCP connection using tokio-util::codec::Framed with LinesCodec
/// This provides proven newline-delimited JSON framing with proper bidirectional communication.
/// The connection must already be registered with [`register_connection`],
/// which returned `outgoing_receiver`.
#[allow(clippy::too_many_arguments)]
async fn handle_tcp_connection_framed(
    stream: TcpStream,
    addr: SocketAddr,
    conn_id: String,
    incoming_sender: mpsc::Sender<TransportMessage>,
    mut outgoing_receiver: mpsc::Receiver<String>,
    connections: Arc<Mutex<HashMap<String, mpsc::Sender<String>>>>,
    idle_timeout: std::time::Duration,
    strict_mode: bool,
    max_message_size: usize,
) -> TransportResult<()> {
    debug!(
        "Handling TCP connection from {} (ID: {}) using Framed<TcpStream, LinesCodec>",
        addr, conn_id
    );

    // Bounded: an unbounded `LinesCodec` buffers a peer's line in full before
    // anything can look at its length, so a newline-free stream was an OOM.
    let framed = Framed::new(stream, BoundedLines::new(max_message_size));
    let (mut sink, mut stream) = framed.split();

    // Clone for cleanup
    let connections_cleanup = connections.clone();
    let cleanup_conn_id = conn_id.clone();

    // Spawn task to handle outgoing messages (responses from server to client)
    let send_conn_id = conn_id.clone();
    let send_task = tokio::spawn(async move {
        while let Some(message) = outgoing_receiver.recv().await {
            debug!(
                "Sending message to connection {}: {}",
                send_conn_id, message
            );

            if let Err(e) = sink.send(message).await {
                error!(
                    "Failed to send message to TCP connection {}: {}",
                    send_conn_id, e
                );
                break;
            }
        }
        debug!("TCP send handler finished for {}", send_conn_id);
    });

    // Any web page can make a browser send an HTTP request to a local port.
    // Its request line isn't JSON, so a connection must open with JSON or be
    // closed, strict mode or not; skipping lines would read the request's
    // body as messages. An oversized line is discarded unread and settles
    // nothing: a request's `Host` line, short and not JSON, still follows it.
    let mut awaiting_json = true;

    // Handle incoming messages using StreamExt with idle timeout
    loop {
        match tokio::time::timeout(idle_timeout, stream.next()).await {
            Ok(Some(result)) => {
                match result {
                    Ok(Line::Oversized) => {
                        // The codec has already skipped to the next newline,
                        // so one oversized message costs only itself — not
                        // the connection and every request still in flight.
                        warn!(
                            "Discarded a message over {} bytes from {} (ID: {})",
                            max_message_size, addr, conn_id
                        );
                    }
                    Ok(Line::Message(line)) => {
                        if line.is_empty() {
                            continue;
                        }

                        debug!("Received message from {} (ID: {}): {}", addr, conn_id, line);

                        // Parse and validate JSON-RPC message
                        match serde_json::from_str::<serde_json::Value>(&line) {
                            Err(_) if awaiting_json => {
                                refuse_non_json_peer(addr, &conn_id);
                                break;
                            }
                            Ok(value) => {
                                awaiting_json = false;

                                // Extract message ID for transport tracking
                                let id = value.get("id").cloned().unwrap_or_else(|| {
                                    serde_json::Value::String(uuid::Uuid::new_v4().to_string())
                                });

                                let message_id = match id {
                                    serde_json::Value::String(s) => MessageId::from(s),
                                    serde_json::Value::Number(n) => {
                                        MessageId::from(n.as_i64().unwrap_or_default())
                                    }
                                    _ => MessageId::from(uuid::Uuid::new_v4()),
                                };

                                // Create transport message with JSON bytes
                                let transport_msg =
                                    TransportMessage::new(message_id, Bytes::from(line));

                                // Waiting for room is the backpressure: the peer's
                                // writes stall in the socket until the receiver
                                // catches up. Dropping the message instead lost
                                // a request or a response outright.
                                if incoming_sender.send(transport_msg).await.is_err() {
                                    warn!(
                                        "Message receiver dropped, closing connection to {} (ID: {})",
                                        addr, conn_id
                                    );
                                    break;
                                }
                            }
                            Err(e) => {
                                error!(
                                    "Failed to parse JSON-RPC message from {} (ID: {}): {}",
                                    addr, conn_id, e
                                );
                                // In strict mode, disconnect on invalid JSON
                                if strict_mode {
                                    warn!(
                                        "Strict mode enabled: closing connection {} (ID: {}) due to invalid JSON",
                                        addr, conn_id
                                    );
                                    break;
                                }
                                // In permissive mode (default), skip invalid messages but keep connection open
                            }
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to read from TCP connection {} (ID: {}): {}",
                            addr, conn_id, e
                        );
                        break;
                    }
                }
            }
            Ok(None) => {
                // Stream ended
                debug!("TCP stream ended for {} (ID: {})", addr, conn_id);
                break;
            }
            Err(_) => {
                // Idle timeout
                warn!(
                    "TCP connection {} (ID: {}) idle for {:?}, closing",
                    addr, conn_id, idle_timeout
                );
                break;
            }
        }
    }

    // Clean up connection
    connections_cleanup.lock().remove(&cleanup_conn_id);
    send_task.abort();
    debug!(
        "TCP connection handler finished for {} (ID: {})",
        addr, conn_id
    );
    Ok(())
}

impl Transport for TcpTransport {
    fn transport_type(&self) -> TransportType {
        TransportType::Tcp
    }

    fn capabilities(&self) -> &TransportCapabilities {
        &self.capabilities
    }

    fn state(&self) -> Pin<Box<dyn Future<Output = TransportState> + Send + '_>> {
        Box::pin(async move { self.state.lock().clone() })
    }

    fn connect(&self) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + '_>> {
        Box::pin(async move {
            if self.remote_addr.is_some() {
                // Client mode
                self.connect_client().await
            } else {
                // Server mode
                self.start_server().await
            }
        })
    }

    fn disconnect(&self) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + '_>> {
        Box::pin(async move {
            info!("Stopping TCP transport");
            *self.state.lock() = TransportState::Disconnecting;

            // ✅ Signal all tasks to shutdown
            let _ = self.shutdown_tx.send(());

            // ✅ Wait for all tasks to complete with timeout
            let mut tasks = self.task_handles.lock().await;
            let task_count = tasks.len();

            if task_count > 0 {
                info!("Waiting for {} TCP tasks to complete", task_count);

                let shutdown_timeout = std::time::Duration::from_secs(5);
                let start = std::time::Instant::now();

                while let Some(result) = tokio::time::timeout(
                    shutdown_timeout.saturating_sub(start.elapsed()),
                    tasks.join_next(),
                )
                .await
                .ok()
                .flatten()
                {
                    if let Err(e) = result
                        && e.is_panic()
                    {
                        warn!("TCP task panicked during shutdown: {:?}", e);
                    }
                }

                // ✅ Abort remaining tasks if timeout occurred
                if !tasks.is_empty() {
                    warn!("Aborting {} TCP tasks due to timeout", tasks.len());
                    tasks.shutdown().await;
                }

                info!("All TCP tasks shutdown complete");
            }

            // Clean up resources
            *self.sender.lock().await = None;
            *self.receiver.lock().await = None;
            *self.state.lock() = TransportState::Disconnected;
            Ok(())
        })
    }

    fn send(
        &self,
        message: TransportMessage,
    ) -> Pin<Box<dyn Future<Output = TransportResult<()>> + Send + '_>> {
        Box::pin(async move {
            self.metrics.messages_sent.fetch_add(1, Ordering::Relaxed);
            self.metrics
                .bytes_sent
                .fetch_add(message.size() as u64, Ordering::Relaxed);

            // JSON-RPC requires valid UTF-8 — refuse non-UTF-8 payloads
            // explicitly rather than `from_utf8_lossy` mangling unexpected
            // bytes into U+FFFD and silently corrupting the wire frame.
            let json_str = std::str::from_utf8(&message.payload).map_err(|e| {
                TransportError::SerializationFailed(format!(
                    "TCP send rejected non-UTF-8 payload: {e}"
                ))
            })?;

            // Send to all active connections (broadcast for server mode).
            // In client mode there is exactly one connection. **Server mode is
            // essentially testing-only**: the public `Transport::send` API has
            // no per-client routing, so a server reply will fan out to *every*
            // connected peer. Multi-tenant deployments should not use the TCP
            // transport's server mode until per-connection send is added.
            let targets: Vec<(String, mpsc::Sender<String>)> = {
                let connections = self.connections.lock();
                if connections.is_empty() {
                    return Err(TransportError::ConnectionFailed(
                        "No active TCP connections".into(),
                    ));
                }
                if connections.len() > 1 {
                    warn!(
                        connection_count = connections.len(),
                        "TCP transport: send() broadcasts to all {} connections; use only \
                         in client mode or single-peer test fixtures (no per-client routing yet)",
                        connections.len()
                    );
                }
                connections
                    .iter()
                    .map(|(conn_id, sender)| (conn_id.clone(), sender.clone()))
                    .collect()
            };

            // Waits while a connection's queue is full: that is the peer not
            // keeping up, and the caller should wait with it. Returning `Ok`
            // and dropping the message left the request waiting for a
            // response that could never come.
            let mut failed_connections = Vec::new();
            for (conn_id, sender) in &targets {
                if sender.send(json_str.to_string()).await.is_err() {
                    warn!("Failed to send message to TCP connection {}", conn_id);
                    failed_connections.push(conn_id.clone());
                }
            }

            // Clean up failed connections
            if !failed_connections.is_empty() {
                let mut connections = self.connections.lock();
                for conn_id in &failed_connections {
                    connections.remove(conn_id);
                }
            }
            if failed_connections.len() == targets.len() {
                return Err(TransportError::ConnectionFailed(
                    "TCP connection closed".into(),
                ));
            }

            Ok(())
        })
    }

    fn receive(
        &self,
    ) -> Pin<Box<dyn Future<Output = TransportResult<Option<TransportMessage>>> + Send + '_>> {
        Box::pin(async move {
            let mut receiver_guard = self.receiver.lock().await;
            if let Some(ref mut receiver) = *receiver_guard {
                match receiver.recv().await {
                    Some(message) => {
                        self.metrics
                            .messages_received
                            .fetch_add(1, Ordering::Relaxed);
                        self.metrics
                            .bytes_received
                            .fetch_add(message.size() as u64, Ordering::Relaxed);
                        Ok(Some(message))
                    }
                    None => {
                        *self.state.lock() = TransportState::Failed {
                            reason: "Channel disconnected".into(),
                        };
                        Err(TransportError::ReceiveFailed(
                            "TCP transport channel closed".into(),
                        ))
                    }
                }
            } else {
                Err(TransportError::ConnectionFailed(
                    "TCP transport not connected".into(),
                ))
            }
        })
    }

    fn metrics(&self) -> Pin<Box<dyn Future<Output = TransportMetrics> + Send + '_>> {
        Box::pin(async move { self.metrics.snapshot() })
    }

    fn endpoint(&self) -> Option<String> {
        if let Some(remote) = self.remote_addr {
            Some(format!("tcp://{remote}"))
        } else {
            Some(format!("tcp://{}", self.bind_addr))
        }
    }
}

/// TCP transport configuration
#[derive(Debug, Clone)]
pub struct TcpConfig {
    /// Bind address for server mode
    pub bind_addr: SocketAddr,
    /// Remote address for client mode
    pub remote_addr: Option<SocketAddr>,
    /// Connection timeout in milliseconds
    pub connect_timeout_ms: u64,
    /// Keep-alive settings
    pub keep_alive: bool,
    /// Buffer sizes
    pub buffer_size: usize,
    /// Maximum concurrent connections (DoS prevention)
    pub max_connections: usize,
    /// Idle connection timeout in seconds (zombie connection prevention)
    pub idle_timeout_secs: u64,
    /// Strict mode: disconnect on invalid JSON (default: false, log and continue).
    /// A connection whose first line isn't JSON is closed either way.
    pub strict_mode: bool,
}

impl Default for TcpConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080"
                .parse()
                .expect("Default TCP bind address should be valid"),
            remote_addr: None,
            connect_timeout_ms: 5000,
            keep_alive: true,
            buffer_size: 8192,
            max_connections: 256,
            idle_timeout_secs: 300,
            strict_mode: false,
        }
    }
}

/// TCP transport builder
#[derive(Debug)]
pub struct TcpTransportBuilder {
    config: TcpConfig,
    max_message_size: usize,
}

impl TcpTransportBuilder {
    /// Create a new TCP transport builder
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: TcpConfig::default(),
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        }
    }

    /// Set bind address
    #[must_use]
    pub const fn bind_addr(mut self, addr: SocketAddr) -> Self {
        self.config.bind_addr = addr;
        self
    }

    /// Set remote address for client mode
    #[must_use]
    pub const fn remote_addr(mut self, addr: SocketAddr) -> Self {
        self.config.remote_addr = Some(addr);
        self
    }

    /// Set connection timeout
    #[must_use]
    pub const fn connect_timeout_ms(mut self, timeout: u64) -> Self {
        self.config.connect_timeout_ms = timeout;
        self
    }

    /// Enable or disable keep-alive
    #[must_use]
    pub const fn keep_alive(mut self, enabled: bool) -> Self {
        self.config.keep_alive = enabled;
        self
    }

    /// Set buffer size
    #[must_use]
    pub const fn buffer_size(mut self, size: usize) -> Self {
        self.config.buffer_size = size;
        self
    }

    /// Set maximum concurrent connections (server mode only)
    #[must_use]
    pub const fn max_connections(mut self, max: usize) -> Self {
        self.config.max_connections = max;
        self
    }

    /// Set idle connection timeout in seconds
    #[must_use]
    pub const fn idle_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.config.idle_timeout_secs = timeout_secs;
        self
    }

    /// Enable strict mode: disconnect on invalid JSON (default: false, log and continue).
    /// A connection whose first line isn't JSON is closed either way.
    #[must_use]
    pub const fn strict_mode(mut self, enabled: bool) -> Self {
        self.config.strict_mode = enabled;
        self
    }

    /// Set the longest newline-delimited message accepted, in bytes
    /// (default: 10 MiB, the server's default).
    ///
    /// A longer message is discarded and logged; the connection stays open.
    #[must_use]
    pub const fn max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes;
        self
    }

    /// Build the TCP transport
    #[must_use]
    pub fn build(self) -> TcpTransport {
        let mut transport = if let Some(remote_addr) = self.config.remote_addr {
            TcpTransport::new_client(self.config.bind_addr, remote_addr)
        } else {
            TcpTransport::new_server(self.config.bind_addr)
        };

        transport.max_connections = self.config.max_connections;
        transport.idle_timeout = std::time::Duration::from_secs(self.config.idle_timeout_secs);
        transport.strict_mode = self.config.strict_mode;
        transport.max_message_size = self.max_message_size;
        transport.capabilities.max_message_size = Some(self.max_message_size);
        transport
    }
}

impl Default for TcpTransportBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tcp_config_default() {
        let config = TcpConfig::default();
        assert_eq!(config.bind_addr.to_string(), "127.0.0.1:8080");
        assert_eq!(config.connect_timeout_ms, 5000);
        assert!(config.keep_alive);
    }

    #[test]
    fn test_tcp_transport_builder() {
        let addr: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let transport = TcpTransportBuilder::new()
            .bind_addr(addr)
            .connect_timeout_ms(10000)
            .buffer_size(4096)
            .build();

        assert_eq!(transport.bind_addr, addr);
        assert_eq!(transport.remote_addr, None);
        assert!(matches!(
            *transport.state.lock(),
            TransportState::Disconnected
        ));
    }

    #[test]
    fn test_tcp_transport_client() {
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let remote_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let transport = TcpTransportBuilder::new()
            .bind_addr(bind_addr)
            .remote_addr(remote_addr)
            .build();

        assert_eq!(transport.remote_addr, Some(remote_addr));
    }

    /// An oversized line is skipped; the connection and the messages after it
    /// survive. The codec used to be unbounded, and the length check after it
    /// closed the connection — failing every request still in flight.
    #[tokio::test]
    async fn an_oversized_line_is_skipped_and_the_connection_survives() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        let transport = TcpTransportBuilder::new()
            .bind_addr("127.0.0.1:0".parse().unwrap())
            .remote_addr(server_addr)
            .max_message_size(256)
            .build();
        transport.connect().await.unwrap();
        let (peer, _) = listener.accept().await.unwrap();
        let (peer_read, mut peer_write) = peer.into_split();

        let oversized = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"pad":"{}"}}}}"#,
            "x".repeat(1024)
        );
        let next = r#"{"jsonrpc":"2.0","id":2,"result":{}}"#;
        peer_write
            .write_all(format!("{oversized}\n{next}\n").as_bytes())
            .await
            .unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_secs(2), transport.receive())
            .await
            .expect("the reader must survive the oversized line")
            .unwrap()
            .expect("a message");
        assert_eq!(received.payload.as_ref(), next.as_bytes());

        // And the connection still carries traffic the other way.
        let ping = r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#;
        transport
            .send(TransportMessage::new(MessageId::from(3), Bytes::from(ping)))
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(peer_read)
            .read_line(&mut line)
            .await
            .unwrap();
        assert_eq!(line.trim_end(), ping);
    }

    /// A peer that falls behind slows the sender down; it doesn't lose
    /// messages. `send` used to return `Ok` and drop the message once the
    /// connection's queue was full.
    #[tokio::test]
    async fn sending_faster_than_the_peer_reads_loses_nothing() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        const MESSAGES: usize = 300;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Arc::new(
            TcpTransportBuilder::new()
                .bind_addr("127.0.0.1:0".parse().unwrap())
                .remote_addr(listener.local_addr().unwrap())
                .build(),
        );
        transport.connect().await.unwrap();
        let (peer, _) = listener.accept().await.unwrap();

        let message = format!(
            r#"{{"jsonrpc":"2.0","method":"n","params":{{"pad":"{}"}}}}"#,
            "x".repeat(16 * 1024)
        );
        let sender = Arc::clone(&transport);
        let sending = tokio::spawn(async move {
            for id in 0..MESSAGES {
                sender
                    .send(TransportMessage::new(
                        MessageId::from(id as i64),
                        Bytes::from(message.clone()),
                    ))
                    .await
                    .unwrap();
            }
        });

        // Far more than the queue and the socket buffers hold, unread.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut lines = BufReader::new(peer).lines();
        let mut received = 0;
        while received < MESSAGES {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("every message arrives")
                .unwrap()
                .unwrap();
            assert!(line.starts_with(r#"{"jsonrpc""#));
            received += 1;
        }
        sending.await.unwrap();
    }

    /// A client can send the moment `connect` returns. The connection used to
    /// be registered by its handler task, so a send before that task first ran
    /// (the client's `initialize`, every time on a single-threaded runtime)
    /// failed with "No active TCP connections".
    #[tokio::test]
    async fn a_client_can_send_as_soon_as_connect_returns() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = TcpTransportBuilder::new()
            .bind_addr("127.0.0.1:0".parse().unwrap())
            .remote_addr(listener.local_addr().unwrap())
            .build();
        transport.connect().await.unwrap();

        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        transport
            .send(TransportMessage::new(MessageId::from(1), Bytes::from(ping)))
            .await
            .expect("send straight after connect");

        let (peer, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(peer).read_line(&mut line).await.unwrap();
        assert_eq!(line.trim_end(), ping);
    }

    /// The request a page's `fetch(..., {method: "POST", mode: "no-cors"})`
    /// sends to a local port, with MCP in its body. Its request line isn't
    /// JSON, so the connection closes before the body is read as messages,
    /// with strict mode off as it is by default.
    #[tokio::test]
    async fn a_connection_that_does_not_open_with_json_is_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let transport = TcpTransportBuilder::new().bind_addr(addr).build();
        transport.connect().await.unwrap();

        let call = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"delete","arguments":{}}}"#;
        let request =
            format!("POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: text/plain\r\n\r\n{call}\n");
        let mut peer = TcpStream::connect(addr).await.unwrap();
        peer.write_all(request.as_bytes()).await.unwrap();

        // A browser holds its end open waiting for an HTTP response, so the
        // transport has to be the one to close.
        let mut reply = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            peer.read_to_end(&mut reply),
        )
        .await
        .expect("the transport closes the connection")
        .unwrap();
        assert!(reply.is_empty());

        let received =
            tokio::time::timeout(std::time::Duration::from_millis(200), transport.receive()).await;
        assert!(received.is_err(), "no message came of it: {received:?}");
    }

    /// An oversized request line is skipped, and the short `Host` line after
    /// it still closes the connection.
    #[tokio::test]
    async fn an_oversized_request_line_does_not_hide_the_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let transport = TcpTransportBuilder::new()
            .bind_addr(addr)
            .max_message_size(256)
            .build();
        transport.connect().await.unwrap();

        let call = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let request = format!(
            "POST /{} HTTP/1.1\r\nHost: {addr}\r\n\r\n{call}\n",
            "a".repeat(1024)
        );
        let mut peer = TcpStream::connect(addr).await.unwrap();
        peer.write_all(request.as_bytes()).await.unwrap();

        let mut reply = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            peer.read_to_end(&mut reply),
        )
        .await
        .expect("the transport closes the connection")
        .unwrap();
        let received =
            tokio::time::timeout(std::time::Duration::from_millis(200), transport.receive()).await;
        assert!(received.is_err(), "no message came of it: {received:?}");
    }

    /// A peer that opens with JSON keeps its connection through a bad line
    /// later, as before.
    #[tokio::test]
    async fn a_bad_line_after_the_first_message_is_skipped() {
        use tokio::io::AsyncWriteExt;

        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap();
        drop(free);
        let transport = TcpTransportBuilder::new().bind_addr(addr).build();
        transport.connect().await.unwrap();

        let first = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let second = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let mut peer = TcpStream::connect(addr).await.unwrap();
        peer.write_all(format!("{first}\nnot json\n{second}\n").as_bytes())
            .await
            .unwrap();

        for expected in [first, second] {
            let message =
                tokio::time::timeout(std::time::Duration::from_secs(5), transport.receive())
                    .await
                    .expect("the message arrives")
                    .unwrap()
                    .expect("a message");
            assert_eq!(message.payload.as_ref(), expected.as_bytes());
        }
    }

    #[tokio::test]
    async fn test_tcp_transport_state() {
        let transport = TcpTransportBuilder::new().build();

        assert_eq!(transport.state().await, TransportState::Disconnected);
        assert_eq!(transport.transport_type(), TransportType::Tcp);
    }
}
