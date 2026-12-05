//! RFC 8252 §7.3 loopback redirect listener for native/CLI OAuth 2.1 clients.
//!
//! Binds an ephemeral port on `127.0.0.1:0` (IPv4 loopback literal, per RFC
//! 8252 §8.3), exposes the resulting `redirect_uri`, waits for a single
//! browser redirect carrying the authorization response, replies with a
//! minimal confirmation page (`Cache-Control: no-store`), and closes.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::OAuthClientError;
use super::flow::CallbackParams;

/// Maximum bytes read from the loopback HTTP request (request line + headers).
const MAX_REQUEST_BYTES: usize = 16 * 1024;

const RESPONSE_OK: &[u8] = b"HTTP/1.1 200 OK\r\n\
Content-Type: text/html; charset=utf-8\r\n\
Cache-Control: no-store\r\n\
Pragma: no-cache\r\n\
Connection: close\r\n\
\r\n\
<!doctype html><html><body><p>Authorization complete. You may close this window.</p></body></html>";

const RESPONSE_BAD_REQUEST: &[u8] = b"HTTP/1.1 400 Bad Request\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n\
\r\n\
Invalid OAuth callback request.";

/// An ephemeral loopback HTTP listener for receiving an OAuth 2.1 redirect
/// callback (RFC 8252 §7.3).
#[derive(Debug)]
pub struct LoopbackListener {
    listener: TcpListener,
    addr: SocketAddr,
    path: String,
}

impl LoopbackListener {
    /// Bind an ephemeral port on `127.0.0.1:0` serving `/callback`.
    ///
    /// # Errors
    /// [`OAuthClientError::Authorization`] if binding the loopback socket fails.
    pub async fn bind() -> Result<Self, OAuthClientError> {
        Self::bind_path("/callback").await
    }

    /// Bind an ephemeral port on `127.0.0.1:0` serving `path` (must start with `/`).
    ///
    /// # Errors
    /// [`OAuthClientError::Authorization`] if `path` does not start with `/` or
    /// binding fails.
    pub async fn bind_path(path: impl Into<String>) -> Result<Self, OAuthClientError> {
        let path = path.into();
        if !path.starts_with('/') {
            return Err(OAuthClientError::Authorization(
                "loopback callback path must start with `/`".into(),
            ));
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            OAuthClientError::Authorization(format!("failed to bind loopback listener: {e}"))
        })?;
        let addr = listener.local_addr().map_err(|e| {
            OAuthClientError::Authorization(format!("failed to inspect loopback address: {e}"))
        })?;
        Ok(Self {
            listener,
            addr,
            path,
        })
    }

    /// The `redirect_uri` to pass to [`OAuthClient`](super::OAuthClient)
    /// (`http://127.0.0.1:{port}{path}`).
    #[must_use]
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.addr.port(), self.path)
    }

    /// Wait up to `timeout` for the browser redirect callback and parse its
    /// query parameters into [`CallbackParams`].
    ///
    /// # Errors
    /// [`OAuthClientError::Authorization`] on timeout, I/O error, or malformed
    /// HTTP request line.
    pub async fn wait_for_callback(
        self,
        timeout: Duration,
    ) -> Result<CallbackParams, OAuthClientError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(OAuthClientError::Authorization(
                    "timed out waiting for OAuth loopback callback".into(),
                ));
            }
            let (mut stream, _) = tokio::time::timeout(remaining, self.listener.accept())
                .await
                .map_err(|_| {
                    OAuthClientError::Authorization(
                        "timed out waiting for OAuth loopback callback".into(),
                    )
                })?
                .map_err(|e| {
                    OAuthClientError::Authorization(format!("loopback accept failed: {e}"))
                })?;

            let mut buf = Vec::with_capacity(1024);
            let mut chunk = [0u8; 1024];
            let read_deadline = remaining.min(Duration::from_secs(5));
            let read_res = tokio::time::timeout(read_deadline, async {
                loop {
                    let n = stream.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_REQUEST_BYTES {
                        break;
                    }
                }
                Ok::<(), std::io::Error>(())
            })
            .await;

            if read_res.is_err() || matches!(read_res, Ok(Err(_))) {
                let _ = stream.write_all(RESPONSE_BAD_REQUEST).await;
                let _ = stream.shutdown().await;
                continue;
            }

            let text = String::from_utf8_lossy(&buf);
            let Some(request_line) = text.lines().next() else {
                let _ = stream.write_all(RESPONSE_BAD_REQUEST).await;
                let _ = stream.shutdown().await;
                continue;
            };
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            if method != "GET" {
                let _ = stream.write_all(RESPONSE_BAD_REQUEST).await;
                let _ = stream.shutdown().await;
                continue;
            }
            let path_only = target.split('?').next().unwrap_or("");
            if path_only != self.path {
                // Ignore browser favicon/preflight requests and keep waiting.
                let _ = stream.write_all(RESPONSE_BAD_REQUEST).await;
                let _ = stream.shutdown().await;
                continue;
            }
            let _ = stream.write_all(RESPONSE_OK).await;
            let _ = stream.shutdown().await;
            let full_url = format!("http://127.0.0.1:{}{target}", self.addr.port());
            return Ok(CallbackParams::from_query(&full_url));
        }
    }
}
