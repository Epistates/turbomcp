//! Shared bearer-token source and cleartext-transport guard for HTTP and
//! WebSocket client transports.

pub use zeroize::Zeroizing;

/// Outbound HTTP authorization material produced by [`BearerSource::authorize_request`]:
/// either a plain `Bearer` header or a sender-constrained `DPoP` header paired
/// with its fresh proof JWT (RFC 9449).
///
/// `Debug` is redacted: neither the token nor the proof is ever rendered.
#[derive(Clone)]
#[non_exhaustive]
pub struct RequestAuthorization {
    /// Complete `Authorization` header value (e.g. `Bearer <tok>` or `DPoP <tok>`).
    pub authorization: Zeroizing<String>,
    /// Raw access token value (passed back as `rejected` on `401`/`403`).
    pub token: Zeroizing<String>,
    /// Fresh RFC 9449 `DPoP` proof JWT when using the `DPoP` scheme.
    pub dpop_proof: Option<Zeroizing<String>>,
}

impl RequestAuthorization {
    /// Build an RFC 6750 `Bearer` authorization header for `token`.
    #[must_use]
    pub fn bearer(token: Zeroizing<String>) -> Self {
        let authorization = Zeroizing::new(format!("Bearer {}", token.as_str()));
        Self {
            authorization,
            token,
            dpop_proof: None,
        }
    }

    /// Build an RFC 9449 `DPoP` authorization header for `token` paired with
    /// its fresh `DPoP` proof JWT.
    #[must_use]
    pub fn dpop(token: Zeroizing<String>, proof: Zeroizing<String>) -> Self {
        let authorization = Zeroizing::new(format!("DPoP {}", token.as_str()));
        Self {
            authorization,
            token,
            dpop_proof: Some(proof),
        }
    }
}

impl std::fmt::Debug for RequestAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = self
            .authorization
            .split_ascii_whitespace()
            .next()
            .unwrap_or("");
        f.debug_struct("RequestAuthorization")
            .field("scheme", &scheme)
            .field("has_dpop_proof", &self.dpop_proof.is_some())
            .finish_non_exhaustive()
    }
}

/// Supplies the bearer token for each outbound request or WebSocket upgrade.
///
/// Consulted per request rather than captured once, because that is what OAuth
/// needs: access tokens are short-lived by design, and a token refreshed out of
/// band has to take effect on the next request without rebuilding the transport
/// and re-running the handshake.
///
/// The token travels as [`Zeroizing`], wiped once the request has used it.
/// (The HTTP stack's own copy, in a header it marks sensitive, is beyond its
/// reach.)
#[async_trait::async_trait]
pub trait BearerSource: Send + Sync + 'static {
    /// The token to present, or `None` to send this request unauthenticated.
    async fn bearer(&self) -> Option<Zeroizing<String>>;

    /// Handle an HTTP authorization rejection. Return true to retry with the
    /// updated credential. At most three challenge retries occur per POST.
    /// `rejected` is the exact token used on that attempt; never log it.
    async fn on_challenge(
        &self,
        _status: u16,
        _header: Option<&str>,
        _rejected: Option<&str>,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// Build the outbound `Authorization` header (and optional `DPoP` proof)
    /// for one HTTP request (`method`, `url`). The default delegates to
    /// [`bearer`](Self::bearer) with the `Bearer` scheme.
    async fn authorize_request(&self, _method: &str, _url: &str) -> Option<RequestAuthorization> {
        self.bearer().await.map(RequestAuthorization::bearer)
    }

    /// Record a `DPoP-Nonce` header observed on a response from `url`
    /// (RFC 9449 §9). The default is a no-op.
    async fn on_dpop_nonce(&self, _url: &str, _nonce: &str) {}

    /// Handle an HTTP `401`/`403` authorization rejection with full context,
    /// including any `DPoP-Nonce` header and the target request `url`.
    /// The default records the nonce (if present) and delegates to
    /// [`on_challenge`](Self::on_challenge).
    async fn on_http_challenge(
        &self,
        status: u16,
        www_authenticate: Option<&str>,
        dpop_nonce: Option<&str>,
        url: &str,
        rejected: Option<&str>,
    ) -> Result<bool, String> {
        if let Some(nonce) = dpop_nonce {
            self.on_dpop_nonce(url, nonce).await;
        }
        self.on_challenge(status, www_authenticate, rejected).await
    }
}

/// A token that never changes.
#[async_trait::async_trait]
impl BearerSource for Zeroizing<String> {
    async fn bearer(&self) -> Option<Zeroizing<String>> {
        Some(self.clone())
    }
}

/// A token that can be replaced in place — the shape a refresh loop wants.
#[async_trait::async_trait]
impl BearerSource for std::sync::Mutex<Option<Zeroizing<String>>> {
    async fn bearer(&self) -> Option<Zeroizing<String>> {
        // The caller's own lock: a panic in the refresh loop that holds it
        // must not also take every request down.
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Returns `Some(host)` if `uri` uses a cleartext scheme (`http` or `ws`) to a
/// host that is NOT loopback (`localhost`, `*.localhost`, `127.0.0.0/8`, `::1`).
#[cfg(any(feature = "websocket-client", test))]
pub(crate) fn cleartext_remote_uri(uri: &http::Uri) -> Option<String> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "ws") {
        return None;
    }
    let host = uri.host()?;
    if is_loopback_host(host) {
        None
    } else {
        Some(host.to_owned())
    }
}

/// Returns `Some(host)` if `url` uses a cleartext scheme (`http://` or `ws://`)
/// to a non-loopback host.
#[cfg(feature = "http-client")]
pub(crate) fn cleartext_remote(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "ws") {
        return None;
    }
    let host = parsed.host_str()?;
    if is_loopback_host(host) {
        None
    } else {
        Some(host.to_owned())
    }
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") || bare.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleartext_remote_uri_checks_loopback() {
        let uri: http::Uri = "ws://mcp.example.com/ws".parse().unwrap();
        assert_eq!(
            cleartext_remote_uri(&uri).as_deref(),
            Some("mcp.example.com")
        );
        for ok in [
            "ws://localhost:8080/ws",
            "ws://sub.localhost/ws",
            "ws://127.0.0.1:8080/ws",
            "ws://[::1]:8080/ws",
            "wss://mcp.example.com/ws",
        ] {
            let uri: http::Uri = ok.parse().unwrap();
            assert_eq!(cleartext_remote_uri(&uri), None, "{ok}");
        }
    }
}
