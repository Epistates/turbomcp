//! The checks every request passes before dispatch: Origin, Host, `Accept`,
//! authentication, and rate limits.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use axum::response::Response;
use ipnet::IpNet;
use turbomcp_core::Identity;
use turbomcp_service::{AuthDecision, RateKey};

use super::HttpState;
use super::config::{HostPolicy, OriginPolicy};
use super::reject::{challenge_response, forbidden, repeated_host_rejection, too_many_requests};

// ---- auth --------------------------------------------------------------------

/// A caller the authenticator let in.
pub(super) struct Authenticated {
    /// The rate-limit identity (issuer + subject), when the principal names one.
    pub(super) subject: Option<String>,
    /// Who it is, attached to the request for the dispatcher.
    pub(super) identity: Identity,
    /// The token it presented, when the authenticator retains tokens.
    pub(super) token: Option<turbomcp_service::SubjectToken>,
}

/// Run the configured authenticator. `Err` carries the challenge response
/// (401/403 + `WWW-Authenticate`); `Ok(None)` is an open endpoint (no
/// authenticator configured, so anonymous).
///
/// The rejection is boxed: an axum `Response` is 128 bytes, and this is
/// awaited on the request path of three handlers, so the unboxed `Result`
/// would widen each of their futures for a branch that only runs when auth
/// fails. The allocation lands on the failure path alone.
pub(super) async fn enforce_auth<S>(
    state: &HttpState<S>,
    headers: &HeaderMap,
) -> Result<Option<Authenticated>, Box<Response>> {
    let Some(authenticator) = state.authenticator.as_ref() else {
        return Ok(None);
    };
    // One credential per request: with two, a proxy in front that checked
    // one copy and this server could each act on a different one.
    let mut credentials = headers.get_all(header::AUTHORIZATION).iter();
    let first = credentials.next();
    if credentials.next().is_some() {
        return Err(Box::new(challenge_response(
            400,
            "Bearer error=\"invalid_request\", error_description=\"more than one Authorization header\"",
        )));
    }
    let authorization = first.and_then(|v| v.to_str().ok());
    match authenticator.authenticate(authorization).await {
        AuthDecision::Allow(identity) => Ok(Some(Authenticated {
            subject: identity.principal_key(),
            identity,
            token: authenticator
                .retains_token()
                .then(|| turbomcp_service::bearer_of(authorization))
                .flatten(),
        })),
        AuthDecision::Challenge {
            status,
            www_authenticate,
            ..
        } => Err(Box::new(challenge_response(status, &www_authenticate))),
        AuthDecision::Unavailable {
            retry_after_secs, ..
        } => Err(Box::new(super::reject::auth_unavailable(retry_after_secs))),
        // A decision this transport doesn't know is not an authorization.
        _ => Err(Box::new(challenge_response(401, "Bearer"))),
    }
}

// ---- rate limiting -----------------------------------------------------------

/// The request's peer IP (or Unix domain socket credentials), if captured.
/// An infallible extractor: a TCP socket carries `ConnectInfo<SocketAddr>`,
/// a Unix domain socket carries [`UnixConnectionInfo`], and oneshot/test
/// harnesses and mounts without connect info simply have neither.
pub(super) struct PeerIp {
    socket: Option<SocketAddr>,
    forwarded: Option<String>,
    version: axum::http::Version,
    #[cfg(unix)]
    unix_cred: Option<super::UnixPeerCredentials>,
    #[cfg(unix)]
    is_unix: bool,
}

impl PeerIp {
    /// Unix peer credentials extracted from the accepted Unix domain socket,
    /// when this request arrived over UDS.
    #[cfg(unix)]
    pub(super) fn unix_credentials(&self) -> Option<super::UnixPeerCredentials> {
        self.unix_cred
    }

    /// The effective client IP for rate limiting. If the direct socket peer is a
    /// trusted proxy, walk `X-Forwarded-For` from the right to the first hop that
    /// isn't itself trusted; otherwise use the socket peer as-is.
    pub(super) fn client_ip(&self, trusted: &[IpNet]) -> Option<IpAddr> {
        // Canonicalize IPv4-mapped IPv6 (`::ffff:10.0.0.1` -> `10.0.0.1`) so
        // dual-stack listeners match IPv4 trusted proxy CIDRs and share
        // per-client rate-limit buckets consistently.
        let socket = self.socket?.ip().to_canonical();
        let is_trusted = |ip: &IpAddr| trusted.iter().any(|net| net.contains(ip));
        if !is_trusted(&socket) {
            return Some(socket);
        }
        let mut candidate = socket;
        for raw in self.forwarded.as_deref().unwrap_or("").rsplit(',') {
            // Never skip an unknown hop to trust an address farther left.
            let Ok(hop) = raw.trim().parse::<IpAddr>() else {
                return Some(socket);
            };
            let hop = hop.to_canonical();
            candidate = hop;
            if !is_trusted(&hop) {
                return Some(hop);
            }
        }
        Some(candidate)
    }

    /// `base` (what protocol the request rides) with the client as this
    /// request's peer: the IP [`client_ip`](Self::client_ip) resolves, and the
    /// socket's port when that IP is the socket's own. Over a Unix domain
    /// socket, records `transport = "unix"` and the peer's UID/GID(/PID).
    pub(super) fn network(
        &self,
        trusted: &[IpNet],
        mut base: turbomcp_service::NetworkFacts,
    ) -> turbomcp_service::NetworkFacts {
        #[cfg(unix)]
        if self.is_unix {
            base.transport = "unix";
            let peer = match self.unix_cred {
                Some(cred) => cred.peer_address(),
                None => "unix".to_owned(),
            };
            return base.with_peer(peer, None);
        }
        match self.client_ip(trusted) {
            Some(ip) => {
                let port = self
                    .socket
                    .filter(|s| s.ip().to_canonical() == ip)
                    .map(|s| s.port());
                base.with_peer(ip.to_string(), port)
            }
            None => base,
        }
    }

    /// The HTTP version the request arrived on, as `network.protocol.version`
    /// spells it.
    pub(super) fn http_version(&self) -> Option<&'static str> {
        use axum::http::Version;
        match self.version {
            Version::HTTP_10 => Some("1.0"),
            Version::HTTP_11 => Some("1.1"),
            Version::HTTP_2 => Some("2"),
            Version::HTTP_3 => Some("3"),
            _ => None,
        }
    }

    /// Read the socket peer and every `X-Forwarded-For` line, joined in
    /// order (RFC 9110 §5.3: several field lines are one comma-separated
    /// list). A line that isn't text makes the whole chain unusable, which
    /// the walk above treats as "stop at the socket".
    pub(super) fn from_parts(parts: &Parts) -> Self {
        let mut iter = parts.headers.get_all("x-forwarded-for").iter();
        let forwarded = match iter.next() {
            None => None,
            Some(first) => match first.to_str() {
                Err(_) => Some("\u{0}".to_owned()),
                Ok(first) => match iter.next() {
                    None => Some(first.to_owned()),
                    Some(second) => match second.to_str() {
                        Err(_) => Some("\u{0}".to_owned()),
                        Ok(second) => {
                            let mut joined = String::with_capacity(first.len() + 1 + second.len());
                            joined.push_str(first);
                            joined.push(',');
                            joined.push_str(second);
                            for next in iter {
                                match next.to_str() {
                                    Ok(s) => {
                                        joined.push(',');
                                        joined.push_str(s);
                                    }
                                    Err(_) => {
                                        joined = "\u{0}".to_owned();
                                        break;
                                    }
                                }
                            }
                            Some(joined)
                        }
                    },
                },
            },
        };
        #[cfg(unix)]
        let unix_info = parts.extensions.get::<super::UnixConnectionInfo>().copied();
        PeerIp {
            version: parts.version,
            socket: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| *addr),
            forwarded,
            #[cfg(unix)]
            unix_cred: unix_info.and_then(|u| u.credentials),
            #[cfg(unix)]
            is_unix: unix_info.is_some(),
        }
    }
}

impl<St: Send + Sync> FromRequestParts<St> for PeerIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &St) -> Result<Self, Infallible> {
        Ok(PeerIp::from_parts(parts))
    }
}

/// Who a request is, for per-caller limits: its authenticated subject, else
/// its client IP, else nobody in particular ([`RateKey::Global`]).
pub(super) fn client_key(subject: Option<&str>, peer_ip: Option<IpAddr>) -> RateKey {
    match subject {
        Some(sub) => RateKey::Subject(sub.to_owned()),
        None => peer_ip.map_or(RateKey::Global, RateKey::client),
    }
}

/// Enforce the rate limit when configured. Charges the request against an
/// identity-derived [`RateKey`] — per authenticated `subject`, else per source
/// IP, else a single global bucket — and returns `Some(429)` if over budget.
pub(super) async fn enforce_rate_limit<S>(
    state: &HttpState<S>,
    subject: Option<&str>,
    peer_ip: Option<IpAddr>,
) -> Option<Response> {
    let limiter = state.rate_limiter.as_ref()?;
    let key = client_key(subject, peer_ip);
    match limiter.charge(&key).await {
        Ok(()) => None,
        Err(retry_after) => Some(too_many_requests(retry_after)),
    }
}

/// Whether the request's `Accept` header lists `required` as supported.
/// Media ranges are matched per RFC 9110 §12.5.1 with specificity precedence:
/// an exact `type/subtype` match overrides `type/*`, which overrides `*/*`,
/// so `Accept: */*, text/event-stream;q=0` properly rejects `text/event-stream`.
/// A missing `Accept` header fails: the spec says the client MUST include one.
pub(super) fn accepts(headers: &HeaderMap, required: &mime::Mime) -> bool {
    accepts_all(headers, [required])
}

/// Parse each range once, keeping independent specificity and quality
/// for each required type. A later exact refusal can override a wildcard.
pub(super) fn accepts_all<const N: usize>(headers: &HeaderMap, required: [&mime::Mime; N]) -> bool {
    let mut best = [(0_u8, 0.0_f32); N];
    for range in headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|accept| accept.split(','))
        .filter_map(|part| part.trim().parse::<mime::Mime>().ok())
    {
        let q = range
            .get_param("q")
            .and_then(|q| q.as_str().parse::<f32>().ok())
            .unwrap_or(1.0);
        if !q.is_finite() || q < 0.0 {
            continue;
        }
        for (required, best) in required.iter().zip(&mut best) {
            let specificity =
                if range.type_() == required.type_() && range.subtype() == required.subtype() {
                    3
                } else if range.type_() == required.type_() && range.subtype() == mime::STAR {
                    2
                } else if range.type_() == mime::STAR && range.subtype() == mime::STAR {
                    1
                } else {
                    continue;
                };
            if specificity > best.0 || (specificity == best.0 && q > best.1) {
                *best = (specificity, q);
            }
        }
    }
    best.iter().all(|(_, q)| *q > 0.0)
}

#[cfg(feature = "oauth")]
use turbomcp_auth::numeric_date_floor;

/// Parse a JWT `NumericDate` claim (RFC 7519 §2) as whole Unix epoch seconds,
/// rounding fractional values down toward earlier expiry.
#[cfg(not(feature = "oauth"))]
fn numeric_date_floor(v: &serde_json::Value) -> Option<u64> {
    let n = v.as_number()?;
    if let Some(seconds) = n.as_u64() {
        return Some(seconds);
    }
    let seconds = n.as_f64().filter(|s| s.is_finite() && *s >= 0.0)?;
    let whole = seconds.floor();
    Some(whole.min(u64::MAX as f64) as u64)
}

/// When a bearer token's `exp` claim (seconds since the epoch, integer or
/// fractional RFC 7519 `NumericDate`) passes: the end of what a long-lived
/// connection or stream it opened may carry.
pub(super) fn expires_at(identity: &turbomcp_core::Identity) -> Option<tokio::time::Instant> {
    let exp = numeric_date_floor(identity.claim("exp")?)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    tokio::time::Instant::now().checked_add(std::time::Duration::from_secs(exp.saturating_sub(now)))
}

/// Whether `identity`'s token is already past its `exp`, though its
/// validator took it (inside a clock-skew allowance): it can serve a
/// request, but not open a stream, which would end the moment it began.
pub(super) fn token_lapsed(identity: &turbomcp_core::Identity) -> bool {
    let Some(exp) = identity.claim("exp").and_then(numeric_date_floor) else {
        return false;
    };
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|now| exp <= now.as_secs())
}

/// Whether the request carries a single `Content-Type: application/json`
/// header (parameters such as `charset` allowed). Duplicate `Content-Type`
/// headers are rejected to prevent content-type smuggling.
pub(super) fn is_json(headers: &HeaderMap) -> bool {
    let mut iter = headers.get_all(header::CONTENT_TYPE).iter();
    let Some(first) = iter.next() else {
        return false;
    };
    if iter.next().is_some() {
        return false;
    }
    first
        .to_str()
        .ok()
        .and_then(|v| v.parse::<mime::Mime>().ok())
        .is_some_and(|m| m.type_() == mime::APPLICATION && m.subtype() == mime::JSON)
}

/// Returns `Some(rejection)` if the request's `Origin` is disallowed (or duplicated), else `None`.
pub(super) fn check_origin(policy: &OriginPolicy, headers: &HeaderMap) -> Option<Response> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = origins.next()?; // no Origin → non-browser → allowed
    match policy {
        OriginPolicy::Any => None,
        OriginPolicy::Allowlist(list) => {
            if origins.next().is_some() {
                return Some(forbidden("duplicate Origin header"));
            }
            let origin = origin.to_str().ok().and_then(normalized_origin);
            (!origin.is_some_and(|origin| list.contains(&origin)))
                .then(|| forbidden("origin not allowed"))
        }
    }
}

/// `origin` as the (scheme, host, port) tuple RFC 6454 compares, serialized:
/// the host lowercased and a default port dropped, so `http://LOCALHOST:80`
/// and `http://localhost` are one origin. `None` for anything that isn't a
/// tuple origin (`null`, a `file:` or `data:` URL), which matches nothing.
pub(super) fn normalized_origin(origin: &str) -> Option<String> {
    if origin
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return None;
    }
    let parsed = url::Url::parse(origin).ok()?;
    // RFC 6454 §6.1: a tuple origin is only `scheme "://" host [ ":" port ]`.
    // Reject userinfo, paths, backslashes, queries, or fragments that
    // `Url::parse` would otherwise normalize away.
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let rest = origin.split_once("://")?.1;
    if rest.contains(['/', '\\', '?', '#', '@']) {
        return None;
    }
    let origin = parsed.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Whether a `Host` header value matches an allowlist entry: exactly, or by
/// host alone when the entry names no port (`localhost` admits
/// `localhost:8080`; `localhost:8080` admits only that port). Case-insensitive,
/// as host names are.
fn host_matches(allowed: &str, host: &str) -> bool {
    // RFC 9110 §7.2: `Host` is `uri-host [ ":" port ]` — never `userinfo@host`.
    if host.contains('@') || host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let (Ok(allowed), Ok(host)) = (
        allowed.parse::<axum::http::uri::Authority>(),
        host.parse::<axum::http::uri::Authority>(),
    ) else {
        return false;
    };
    allowed.host().eq_ignore_ascii_case(host.host())
        && allowed
            .port_u16()
            .is_none_or(|port| host.port_u16() == Some(port))
}

/// Returns `Some(rejection)` if the request's `Host` is disallowed, else `None`.
/// Unlike `Origin`, `Host` is always present, so `Allowlist` mode rejects a
/// missing/unmatched `Host` — the point is to pin the server's expected host(s).
/// The authority is the `Host` header, or on HTTP/2 (where it travels as
/// `:authority` and no `Host` is synthesized) the request target's.
pub(super) fn check_host(
    policy: &HostPolicy,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Option<Response> {
    // RFC 9112 §3.2: a request with more than one Host line MUST be a `400`,
    // whatever the policy: two readers can take it for two hosts.
    let mut host_headers = headers.get_all(header::HOST).iter();
    if host_headers.next().is_some() && host_headers.next().is_some() {
        return Some(repeated_host_rejection());
    }
    match policy {
        HostPolicy::Default | HostPolicy::Any => None,
        HostPolicy::Allowlist(list) => {
            let header_host = match headers.get(header::HOST) {
                Some(h) => {
                    let Ok(s) = h.to_str() else {
                        return Some(forbidden("host not allowed"));
                    };
                    Some(s)
                }
                None => None,
            };
            let uri_host = uri.authority().map(axum::http::uri::Authority::as_str);
            // If both `Host` and request-URI authority are present, they must
            // agree so a smuggling mismatch cannot pass the allowlist.
            if let (Some(h), Some(u)) = (header_host, uri_host) {
                let (Ok(ha), Ok(ua)) = (
                    h.parse::<axum::http::uri::Authority>(),
                    u.parse::<axum::http::uri::Authority>(),
                ) else {
                    return Some(forbidden("host not allowed"));
                };
                if !ha.host().eq_ignore_ascii_case(ua.host()) || ha.port_u16() != ua.port_u16() {
                    return Some(forbidden("host header disagrees with request authority"));
                }
            }
            let host = header_host.or(uri_host).unwrap_or_default();
            (!list.iter().any(|allowed| host_matches(allowed, host)))
                .then(|| forbidden("host not allowed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn origins_compare_as_origins() {
        let policy =
            OriginPolicy::Allowlist(vec![normalized_origin("http://localhost:3000").unwrap()]);
        let from = |origin: &'static str| {
            let mut h = HeaderMap::new();
            h.insert(header::ORIGIN, HeaderValue::from_static(origin));
            check_origin(&policy, &h).is_none()
        };
        assert!(from("http://localhost:3000"));
        assert!(from("http://LOCALHOST:3000"), "hosts are case-insensitive");
        assert!(!from("http://localhost:3001"));
        assert!(!from("https://localhost:3000"));
        assert!(!from("null"));
        assert_eq!(
            normalized_origin("https://App.Example.com:443"),
            normalized_origin("https://app.example.com")
        );
        for bad in [
            "http://localhost:3000/path",
            "http://local\thost:3000",
            " http://localhost:3000",
            "http://localhost:3000/",
            "http://localhost:3000\\evil",
            "http://localhost:3000?q=1",
            "http://localhost:3000#frag",
            "http://user@localhost:3000",
            "http://user:pass@localhost:3000",
        ] {
            assert_eq!(normalized_origin(bad), None, "{bad}");
        }
    }

    /// Over HTTP/2 the authority is `:authority`, with no `Host` header.
    #[test]
    fn the_host_check_reads_the_authority_when_there_is_no_host_header() {
        let policy = HostPolicy::Allowlist(vec!["mcp.example.com".into()]);
        let uri: axum::http::Uri = "https://mcp.example.com/mcp".parse().unwrap();
        assert!(check_host(&policy, &HeaderMap::new(), &uri).is_none());
        let other: axum::http::Uri = "https://evil.example/mcp".parse().unwrap();
        assert!(check_host(&policy, &HeaderMap::new(), &other).is_some());
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn net(s: &str) -> IpNet {
        s.parse::<IpNet>().unwrap_or_else(|_| ip(s).into())
    }

    /// A trusted range covers every address in it: a pod network or a cloud
    /// load balancer's subnet, which a list of single addresses can't name.
    #[test]
    fn client_ip_trusts_a_proxy_range() {
        let p = peer("10.1.2.3", Some("203.0.113.7, 10.9.8.7"));
        assert_eq!(p.client_ip(&[net("10.0.0.0/8")]), Some(ip("203.0.113.7")));
    }

    /// Every `X-Forwarded-For` line counts. A proxy that appends its own line
    /// puts the trustworthy entry in the *last* one; reading only the first
    /// line took whatever the client wrote there.
    #[test]
    fn client_ip_reads_every_forwarded_line() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("6.6.6.6"));
        headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.7"));
        let mut request = axum::http::Request::builder().body(()).unwrap();
        *request.headers_mut() = headers;
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 1], 443))));
        let (parts, ()) = request.into_parts();
        let p = PeerIp::from_parts(&parts);
        assert_eq!(p.client_ip(&[net("10.0.0.1")]), Some(ip("203.0.113.7")));
    }

    fn peer(socket: &str, xff: Option<&str>) -> PeerIp {
        PeerIp {
            socket: Some(SocketAddr::new(ip(socket), 50_000)),
            forwarded: xff.map(str::to_owned),
            version: axum::http::Version::HTTP_11,
            #[cfg(unix)]
            unix_cred: None,
            #[cfg(unix)]
            is_unix: false,
        }
    }

    /// The network facts name the client the rate limiter sees, with the
    /// socket's port only when that client is the socket's own peer.
    #[test]
    fn network_facts_name_the_resolved_client() {
        let base = turbomcp_service::NetworkFacts::http(Some("1.1"));
        let direct = peer("203.0.113.9", None).network(&[], base.clone());
        assert_eq!(direct.peer_address.as_deref(), Some("203.0.113.9"));
        assert_eq!(direct.peer_port, Some(50_000));
        let proxied =
            peer("10.0.0.1", Some("203.0.113.7")).network(&[net("10.0.0.1")], base.clone());
        assert_eq!(proxied.peer_address.as_deref(), Some("203.0.113.7"));
        assert_eq!(proxied.peer_port, None, "the port is the proxy's");
        let mapped = peer("::ffff:203.0.113.9", None).network(&[], base);
        assert_eq!(mapped.peer_address.as_deref(), Some("203.0.113.9"));
        assert_eq!(
            mapped.peer_port,
            Some(50_000),
            "canonicalized IPv4-mapped socket still keeps its port"
        );
    }

    #[test]
    fn client_ip_uses_socket_when_no_trusted_proxies() {
        // Even with an XFF header, an empty trust list ignores it (unspoofable).
        let p = peer("203.0.113.9", Some("1.2.3.4"));
        assert_eq!(p.client_ip(&[]), Some(ip("203.0.113.9")));
    }

    #[test]
    fn client_ip_ignores_xff_from_untrusted_peer() {
        let p = peer("203.0.113.9", Some("1.2.3.4"));
        assert_eq!(p.client_ip(&[net("10.0.0.1")]), Some(ip("203.0.113.9")));
    }

    #[test]
    fn client_ip_uses_xff_behind_trusted_proxy() {
        // Peer is the trusted LB; the real client is the rightmost untrusted hop.
        let p = peer("10.0.0.1", Some("9.9.9.9, 203.0.113.7"));
        assert_eq!(p.client_ip(&[net("10.0.0.1")]), Some(ip("203.0.113.7")));
    }

    #[test]
    fn client_ip_skips_trusted_hops_in_xff() {
        // Two trusted proxies chained: skip both, take the client.
        let p = peer("10.0.0.1", Some("203.0.113.7, 10.0.0.2"));
        let trusted = [net("10.0.0.1"), net("10.0.0.2")];
        assert_eq!(p.client_ip(&trusted), Some(ip("203.0.113.7")));
    }

    #[test]
    fn client_ip_does_not_skip_malformed_proxy_boundaries() {
        let trusted = [net("10.0.0.1"), net("10.0.0.2")];
        for header in ["1.2.3.4, unknown", "1.2.3.4,,10.0.0.2", "1.2.3.4, [::1]"] {
            assert_eq!(
                peer("10.0.0.1", Some(header)).client_ip(&trusted),
                Some(ip("10.0.0.1"))
            );
        }
        // Entries left of the first untrusted peer are controlled by that peer.
        assert_eq!(
            peer("10.0.0.1", Some("garbage, 2001:db8::7, 10.0.0.2")).client_ip(&trusted),
            Some(ip("2001:db8::7"))
        );
        assert_eq!(
            PeerIp {
                socket: None,
                forwarded: Some("1.2.3.4".into()),
                version: axum::http::Version::HTTP_11,
                #[cfg(unix)]
                unix_cred: None,
                #[cfg(unix)]
                is_unix: false,
            }
            .client_ip(&trusted),
            None
        );
    }

    /// An allowlisted host without a port admits it on any port: the
    /// natural `allow_host("localhost")` refused `Host: localhost:8080`.
    #[test]
    fn a_host_entry_matches_by_authority() {
        assert!(host_matches("localhost", "localhost:8080"));
        assert!(host_matches("localhost", "localhost"));
        assert!(host_matches("MCP.example.com", "mcp.example.com:443"));
        assert!(host_matches("localhost:8080", "localhost:8080"));
        assert!(!host_matches("localhost:8080", "localhost:9090"));
        assert!(!host_matches("localhost:8080", "localhost"));
        assert!(!host_matches("localhost", "localhost.evil.com"));
        assert!(!host_matches("localhost", ""));
    }

    /// "A weight of 0 means not acceptable."
    #[test]
    fn a_zero_weight_media_range_is_not_accepted() {
        let with = |accept: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT, HeaderValue::from_str(accept).unwrap());
            h
        };
        assert!(accepts(
            &with("application/json, text/event-stream;q=0.5"),
            &mime::TEXT_EVENT_STREAM
        ));
        assert!(!accepts(
            &with("application/json, text/event-stream;q=0"),
            &mime::TEXT_EVENT_STREAM
        ));
        assert!(!accepts(&with("*/*;q=0.0"), &mime::APPLICATION_JSON));
        let both = [&mime::APPLICATION_JSON, &mime::TEXT_EVENT_STREAM];
        for range in ["*/*, text/event-stream;q=0", "application/json;q=0, */*"] {
            assert!(!accepts_all(&with(range), both));
        }
        assert!(accepts_all(&with("application/*, text/*"), both));
    }

    /// RFC 9110 lets the two types arrive on two `Accept` lines.
    #[test]
    fn every_accept_line_counts() {
        let mut h = HeaderMap::new();
        h.append(header::ACCEPT, HeaderValue::from_static("application/json"));
        h.append(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );
        assert!(accepts(&h, &mime::APPLICATION_JSON));
        assert!(accepts(&h, &mime::TEXT_EVENT_STREAM));
        let both = [&mime::APPLICATION_JSON, &mime::TEXT_EVENT_STREAM];
        assert!(accepts_all(&h, both));
        h.append(header::ACCEPT, "*/*;q=1".parse().unwrap());
        assert!(accepts_all(&h, both));
        assert!(!accepts(&HeaderMap::new(), &mime::APPLICATION_JSON));
    }

    #[test]
    fn fractional_jwt_exp_claims_enforce_stream_expiry() {
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let with_exp = |exp: serde_json::Value| {
            let mut map = serde_json::Map::new();
            map.insert("exp".to_owned(), exp);
            Identity::bearer("alice", map)
        };

        let past = with_exp(json!(1_700_000_000.5));
        assert!(token_lapsed(&past), "fractional past exp must lapse");
        assert!(expires_at(&past).is_some());

        let future = with_exp(json!(now as f64 + 60.75));
        assert!(!token_lapsed(&future), "fractional future exp is live");
        assert!(expires_at(&future).is_some());

        let negative = with_exp(json!(-1.5));
        assert!(!token_lapsed(&negative));
        assert!(expires_at(&negative).is_none());

        let non_numeric = with_exp(json!("1700000000"));
        assert!(!token_lapsed(&non_numeric));
        assert!(expires_at(&non_numeric).is_none());
    }
}
