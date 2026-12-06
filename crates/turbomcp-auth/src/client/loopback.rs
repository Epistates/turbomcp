//! RFC 8252 §7.3 loopback redirect listener for native and CLI OAuth 2.1
//! clients.
//!
//! [`LoopbackListener::bind`] takes an ephemeral port on `127.0.0.1` (the
//! IPv4 loopback literal, RFC 8252 §8.3) and gives the `redirect_uri` to
//! build the [`OAuthClient`](super::OAuthClient) with.
//! [`LoopbackListener::wait_for_callback`] then serves HTTP/1.1 there until
//! the redirect carrying the authorization's own `state` arrives. Anything
//! else, such as a favicon fetch, a browser's speculative connection, or a
//! request from another local process without that `state`, is answered and
//! ignored. It can neither end the wait nor hold up the real redirect.

use std::convert::Infallible;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use super::OAuthClientError;
use super::flow::{CallbackParams, PendingAuthorization, ct_eq};

/// How long one connection may stay open. A browser sends its request at
/// once; one that idles (a speculative preconnect) is closed after this.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);

/// Connections served at once. Past it, new ones wait in the accept queue
/// until one closes, rather than being refused.
const MAX_CONNECTIONS: usize = 32;

const TEXT: &str = "text/plain; charset=utf-8";
const HTML: &str = "text/html; charset=utf-8";

const PAGE_COMPLETE: &str = "<!doctype html><html><head><title>Signed in</title></head>\
<body><p>Sign-in is complete. You can close this window and return to the application.</p>\
</body></html>";

// Shows none of the redirect's `error` parameters: until `complete` has
// checked `iss` (RFC 9207), they may come from the wrong server.
const PAGE_FAILED: &str = "<!doctype html><html><head><title>Sign-in failed</title></head>\
<body><p>Sign-in didn't complete. You can close this window; the application has the \
details.</p></body></html>";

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

    /// Serve the callback path until the redirect for `pending` arrives, at
    /// most `timeout`, and return its parameters for
    /// [`OAuthClient::complete`](super::OAuthClient::complete).
    ///
    /// Only a `GET` of the callback path whose `state` is `pending`'s (the
    /// comparison is constant-time) ends the wait, with a code or with the
    /// authorization server's `error`, and its page says which. Every other
    /// request is answered `404`, `405` or `400` and the wait goes on.
    /// Connections are served concurrently, so an idle one doesn't hold up
    /// the rest. The port closes when this returns.
    ///
    /// # Errors
    /// [`OAuthClientError::Authorization`] on timeout, or if the socket stops
    /// accepting connections.
    pub async fn wait_for_callback(
        self,
        pending: &PendingAuthorization,
        timeout: Duration,
    ) -> Result<CallbackParams, OAuthClientError> {
        let callback = Arc::new(Callback {
            path: self.path,
            state: pending.state.clone(),
        });
        // Dropped on return, which aborts every connection still open.
        let mut connections = JoinSet::new();
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                () = &mut deadline => {
                    return Err(OAuthClientError::Authorization(
                        "timed out waiting for OAuth loopback callback".into(),
                    ));
                }
                accepted = self.listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    match accepted {
                        Ok((stream, _)) => {
                            connections.spawn(serve(stream, Arc::clone(&callback)));
                        }
                        // One connection's failure, not the listener's.
                        Err(e) if matches!(
                            e.kind(),
                            ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
                        ) => {}
                        Err(e) => {
                            return Err(OAuthClientError::Authorization(format!(
                                "loopback accept failed: {e}"
                            )));
                        }
                    }
                }
                Some(served) = connections.join_next() => {
                    if let Ok(Some(params)) = served {
                        return Ok(params);
                    }
                }
            }
        }
    }
}

/// What the redirect must match.
struct Callback {
    path: String,
    state: String,
}

/// Serve one connection: one request, since keep-alive is off. Returns the
/// redirect's parameters if that request was the redirect, once its page
/// has been written.
async fn serve(stream: TcpStream, callback: Arc<Callback>) -> Option<CallbackParams> {
    let received = Arc::new(Mutex::new(None));
    let service = {
        let received = Arc::clone(&received);
        hyper::service::service_fn(move |request: Request<Incoming>| {
            let response = answer(&request, &callback, &received);
            std::future::ready(Ok::<_, Infallible>(response))
        })
    };
    let connection = hyper::server::conn::http1::Builder::new()
        .keep_alive(false)
        .serve_connection(TokioIo::new(stream), service);
    // A failed write (the browser went away) doesn't undo a redirect that
    // already arrived.
    let _ = tokio::time::timeout(CONNECTION_TIMEOUT, connection).await;
    received.lock().take()
}

fn answer(
    request: &Request<Incoming>,
    callback: &Callback,
    received: &Mutex<Option<CallbackParams>>,
) -> Response<String> {
    if request.uri().path() != callback.path {
        return page(StatusCode::NOT_FOUND, TEXT, "Not found.");
    }
    if request.method() != Method::GET {
        let mut response = page(StatusCode::METHOD_NOT_ALLOWED, TEXT, "Method not allowed.");
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET"));
        return response;
    }
    // The leading `?` keeps a `?` inside the query from reading as the start
    // of one.
    let params =
        CallbackParams::from_query(&format!("?{}", request.uri().query().unwrap_or_default()));
    let ours = params
        .state
        .as_deref()
        .is_some_and(|state| ct_eq(state.as_bytes(), callback.state.as_bytes()));
    if !ours {
        return page(
            StatusCode::BAD_REQUEST,
            TEXT,
            "This isn't the redirect for the sign-in in progress.",
        );
    }
    let body = if params.error.is_some() {
        PAGE_FAILED
    } else {
        PAGE_COMPLETE
    };
    *received.lock() = Some(params);
    page(StatusCode::OK, HTML, body)
}

fn page(status: StatusCode, content_type: &'static str, body: &'static str) -> Response<String> {
    let mut response = Response::new(body.to_owned());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    // The redirect's URL holds the authorization code: keep the page out of
    // caches and its URL out of any `Referer`.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}
