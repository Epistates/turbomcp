//! Outbound OAuth/JWKS policy. [`NetworkPolicy::default`] reaches private
//! HTTPS endpoints (an operator's own JWKS or authorization server);
//! [`NetworkPolicy::public_only`] is for URLs someone else chose, and is what
//! the OAuth client engine uses unless told otherwise.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;

/// RFC 6749 §2.3.1: form-urlencode OAuth client credentials before Basic encoding.
#[cfg(any(feature = "oauth-client", feature = "introspection"))]
pub(crate) fn form_urlencode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Format a URL for `Debug` output with userinfo, query string, and fragment
/// stripped so embedded credentials or tokens (`?token=secret`, `user:pass@`)
/// never leak into logs.
#[cfg(any(feature = "oauth-client", feature = "introspection"))]
pub(crate) fn sanitize_url_for_debug(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.into()
        }
        Err(_) => "<invalid-url>".to_owned(),
    }
}

/// Well-known cloud instance-metadata hostnames blocked when `public_only` is
/// enabled, before any DNS query is issued.
const CLOUD_METADATA_HOSTS: &[&str] = &[
    "metadata",
    "metadata.google.internal",
    "metadata.azure.internal",
];

fn is_cloud_metadata_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    CLOUD_METADATA_HOSTS.contains(&normalized.as_str())
}

/// An HTTP client bound to the [`NetworkPolicy`] it was built under.
///
/// Construct via [`NetworkPolicy::policy_client`] or
/// [`NetworkPolicy::build_policy_client`]. The discovery and registration
/// helpers that take one check each URL with
/// [`NetworkPolicy::validate_url`] and send it through this client, whose
/// redirects are off, which uses no proxy, and whose resolver checks every
/// address a host name resolves to.
#[derive(Clone, Debug)]
pub struct PolicyHttpClient {
    http: reqwest::Client,
    policy: NetworkPolicy,
}

impl PolicyHttpClient {
    /// A client under [`NetworkPolicy::public_only`]: what to fetch URLs a
    /// server chose with (OAuth discovery and registration), so a hostile
    /// one can't aim it at the inside network.
    ///
    /// # Errors
    /// Returns an error if the TLS/HTTP client cannot be initialized.
    pub fn public_only() -> Result<Self, reqwest::Error> {
        NetworkPolicy::public_only().policy_client()
    }

    /// The underlying [`reqwest::Client`], built with this client's policy.
    ///
    /// Its resolver checks host names only: a URL that names an IP address,
    /// or the wrong scheme, isn't checked until something calls
    /// [`NetworkPolicy::validate_url`], as this crate's helpers do. Check a
    /// URL from elsewhere with it before sending through this client.
    #[must_use]
    pub fn client(&self) -> &reqwest::Client {
        &self.http
    }

    /// The [`NetworkPolicy`] enforced by this client.
    #[must_use]
    pub fn policy(&self) -> &NetworkPolicy {
        &self.policy
    }
}

/// Network and body budgets for authorization traffic.
///
/// Construct with [`Default`] or [`public_only`](Self::public_only) and adjust
/// with the `with_*` methods; the field set grows as the policy does.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct NetworkPolicy {
    /// Deadline for an HTTP operation. SDK-built clients apply it across
    /// headers and body; custom clients also get separate header/body bounds.
    pub timeout: Duration,
    /// Maximum decompressed metadata, token, registration, or JWKS body.
    pub max_response_bytes: usize,
    /// Reject private/reserved literal and DNS-resolved addresses. Disables
    /// environment proxies so they cannot bypass address filtering.
    pub public_only: bool,
    /// Allow HTTP on loopback for native/local development servers.
    pub allow_loopback_http: bool,
    /// Ranges permitted despite [`public_only`](Self::public_only), consulted
    /// only after the reserved-range check. Empty by default.
    ///
    /// This is the difference between a policy an operator can adopt and one
    /// they have to turn off. A deployment that accepts untrusted endpoint URLs
    /// *and* runs its own authorization server on `10.42.0.0/16` would
    /// otherwise have to choose between SSRF exposure and not working — and
    /// the single switch reopens CGNAT, link-local, the cloud metadata address,
    /// and every other reserved range along with the one it needed.
    pub allow_ranges: Vec<IpNet>,
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_response_bytes: 1024 * 1024,
            public_only: false,
            allow_loopback_http: true,
            allow_ranges: Vec::new(),
        }
    }
}

impl NetworkPolicy {
    /// Policy for server-side clients accepting untrusted endpoint URLs.
    #[must_use]
    pub fn public_only() -> Self {
        Self {
            public_only: true,
            allow_loopback_http: false,
            ..Self::default()
        }
    }

    /// Set the per-operation deadline.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the maximum decompressed response body.
    #[must_use]
    pub fn with_max_response_bytes(mut self, max: usize) -> Self {
        self.max_response_bytes = max;
        self
    }

    /// Choose whether only public addresses may be reached.
    #[must_use]
    pub fn with_public_only(mut self, public_only: bool) -> Self {
        self.public_only = public_only;
        self
    }

    /// Choose whether plaintext HTTP is allowed on loopback.
    #[must_use]
    pub fn with_loopback_http(mut self, allow: bool) -> Self {
        self.allow_loopback_http = allow;
        self
    }

    /// Permit these ranges despite [`public_only`](Self::public_only). Replaces
    /// any previously set ranges.
    #[must_use]
    pub fn with_allowed_ranges(mut self, ranges: impl IntoIterator<Item = IpNet>) -> Self {
        self.allow_ranges = ranges.into_iter().collect();
        self
    }

    /// Whether this policy permits connecting to `ip`.
    ///
    /// Performs no I/O: custom HTTP clients (such as `hyper` or `ureq`) can
    /// call this on every resolved address before opening a socket, getting
    /// the same IPv4/IPv6/NAT64/mapped-IPv4 and [`allow_ranges`](Self::allow_ranges)
    /// evaluation that SDK-built clients enforce.
    #[must_use]
    pub fn permits_ip(&self, ip: IpAddr) -> bool {
        if !self.public_only {
            return true;
        }
        // `::ffff:10.0.0.1` and `64:ff9b::a00:1` are `10.0.0.1`; normalize
        // before either check so the spellings of one host cannot disagree.
        let ip = match ip {
            IpAddr::V6(v6) => embedded_ipv4(v6).map_or(ip, IpAddr::V4),
            v4 => v4,
        };
        public_address(ip) || self.allow_ranges.iter().any(|net| net.contains(&ip))
    }

    /// Build an HTTP client with redirects disabled, deadlines, and this DNS policy.
    /// # Errors
    /// Returns an error if the TLS/HTTP client cannot be initialized.
    pub fn http_client(&self) -> Result<reqwest::Client, reqwest::Error> {
        self.client_builder().timeout(self.timeout).build()
    }

    /// Build a [`PolicyHttpClient`] pairing an enforced [`reqwest::Client`]
    /// with this [`NetworkPolicy`], for standalone discovery and registration
    /// helpers.
    ///
    /// # Errors
    /// Returns an error if the TLS/HTTP client cannot be initialized.
    pub fn policy_client(&self) -> Result<PolicyHttpClient, reqwest::Error> {
        Ok(PolicyHttpClient {
            http: self.http_client()?,
            policy: self.clone(),
        })
    }

    /// [`build_http_client`](Self::build_http_client), returning a
    /// [`PolicyHttpClient`].
    ///
    /// # Errors
    /// Returns an error if the TLS/HTTP client cannot be initialized.
    pub fn build_policy_client(
        &self,
        customize: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<PolicyHttpClient, reqwest::Error> {
        Ok(PolicyHttpClient {
            http: self.build_http_client(customize)?,
            policy: self.clone(),
        })
    }

    /// Customize a [`reqwest::ClientBuilder`] (for custom TLS roots, client
    /// certificates, or default headers). This policy's redirect, proxy and
    /// resolver settings are applied again after `customize`, so it can't
    /// turn them off. It can still pin a name to an address with
    /// [`resolve`](reqwest::ClientBuilder::resolve) or
    /// [`resolve_to_addrs`](reqwest::ClientBuilder::resolve_to_addrs), which
    /// reqwest consults before any resolver: an address pinned that way is
    /// never checked against this policy.
    ///
    /// # Errors
    /// Returns an error if the TLS/HTTP client cannot be initialized.
    pub fn build_http_client(
        &self,
        customize: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<reqwest::Client, reqwest::Error> {
        // Re-applied after `customize`, so the closure can neither follow
        // redirects, add a proxy, nor swap the resolver.
        customize(self.client_builder().timeout(self.timeout))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(PolicyResolver {
                policy: self.clone(),
            }))
            .build()
    }

    /// An HTTP client builder under this policy (redirects disabled, no
    /// environment proxy, every DNS answer checked, a bounded connect), with
    /// no deadline on a whole request: for long-lived streams, such as an MCP
    /// connection's, that [`http_client`](Self::http_client)'s deadline would
    /// cut off. Add your own headers, roots or client certificate.
    ///
    /// No proxy under any policy: a proxy resolves the host itself, past the
    /// policy's resolver, and reqwest sends even a loopback `http://` URL
    /// through `HTTP_PROXY`, in plaintext.
    pub fn client_builder(&self) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(PolicyResolver {
                policy: self.clone(),
            }))
            .connect_timeout(self.timeout.min(Duration::from_secs(10)))
    }

    /// Resolve `host` the way this policy's clients do: every answer must be
    /// an address the policy permits, or none is returned. For connections
    /// that don't go through a [`client_builder`](Self::client_builder)
    /// client (a WebSocket's), so connecting to what this returns can't be
    /// rebound elsewhere between the check and the connect.
    ///
    /// # Errors
    /// The name not resolving, or resolving to an address the policy refuses.
    pub async fn resolve(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let host = host.trim_matches(['[', ']']);
        let name = host.trim_end_matches('.').to_ascii_lowercase();
        if self.public_only && is_cloud_metadata_host(&name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "cloud metadata hostnames are refused by this network policy",
            ));
        }
        let addresses: Vec<SocketAddr> = if let Ok(ip) = name.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else if name == "localhost" || name.ends_with(".localhost") {
            // The plaintext exception must stay on loopback regardless of a
            // resolver's search domains or DNS answers. Prefer IPv4 loopback
            // and fall back to IPv6 loopback when a policy allows `::1` alone.
            let v4 = SocketAddr::from(([127, 0, 0, 1], port));
            let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
            if self.permits_ip(v4.ip()) || !self.permits_ip(v6.ip()) {
                vec![v4]
            } else {
                vec![v6]
            }
        } else {
            tokio::net::lookup_host((host, port)).await?.collect()
        };
        // Every answer must pass: a reply mixing a public address with a
        // private one is the shape a rebinding attack takes, and the
        // connector is free to pick either.
        if addresses.is_empty() || !addresses.iter().all(|a| self.permits_ip(a.ip())) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "DNS returned an address this network policy refuses",
            ));
        }
        Ok(addresses)
    }

    /// Validate a URL before making any connection.
    /// # Errors
    /// Rejects unsafe schemes, credentials, fragments, or disallowed addresses.
    pub fn validate_url(&self, raw: &str) -> Result<(), String> {
        let url = reqwest::Url::parse(raw).map_err(|_| "invalid endpoint URL")?;
        let host = url
            .host_str()
            .ok_or("endpoint has no host")?
            .trim_matches(['[', ']']);
        let ip = host.parse::<IpAddr>().ok();
        let local = ip.is_some_and(|ip| ip.is_loopback())
            || host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
            || host.trim_end_matches('.').ends_with(".localhost");
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err("endpoint credentials and fragments are forbidden".into());
        }
        if url.scheme() != "https" && !(url.scheme() == "http" && local && self.allow_loopback_http)
        {
            return Err(
                "endpoint must use HTTPS (plaintext HTTP only on loopback, and only when the \
                 NetworkPolicy allows it)"
                    .into(),
            );
        }
        if self.public_only && is_cloud_metadata_host(host) {
            return Err(
                "endpoint host is a cloud metadata service refused by public_only NetworkPolicy"
                    .into(),
            );
        }
        // A name is only checkable once resolved (the resolver does that), with
        // the exception of the loopback names, which resolve nowhere else.
        // Match `resolve()`'s behavior when only IPv6 loopback (`::1`) is allowed.
        let allowed = match ip {
            Some(ip) => self.permits_ip(ip),
            None if local => {
                self.permits_ip(IpAddr::from([127, 0, 0, 1]))
                    || self.permits_ip(IpAddr::V6(Ipv6Addr::LOCALHOST))
            }
            None => true,
        };
        if !allowed {
            return Err(
                "endpoint address is neither public nor in an allowed range (for a trusted \
                 internal or local server, relax the NetworkPolicy: NetworkPolicy::default() \
                 or with_allowed_ranges)"
                    .into(),
            );
        }
        Ok(())
    }

    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    pub(crate) async fn send(
        &self,
        client: &reqwest::Client,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, String> {
        let request = request.build().map_err(|e| e.to_string())?;
        self.validate_url(request.url().as_str())?;
        tokio::time::timeout(self.timeout, client.execute(request))
            .await
            .map_err(|_| "authorization request deadline exceeded".to_owned())?
            .map_err(|e| e.without_url().to_string())
    }

    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    pub(crate) async fn body(&self, response: reqwest::Response) -> Result<Vec<u8>, String> {
        let mut bytes = self.secret_body(response).await?;
        Ok(std::mem::take(&mut *bytes))
    }

    /// [`body`](Self::body) for an answer that carries secrets (a token
    /// response, a registered client's secret): every buffer this fills is
    /// wiped when dropped, the ones outgrown on the way included. What the
    /// HTTP stack buffered below this is out of its reach.
    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    pub(crate) async fn secret_body(
        &self,
        mut response: reqwest::Response,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, String> {
        use zeroize::Zeroizing;
        let limit = self.max_response_bytes;
        let declared = response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or(0);
        tokio::time::timeout(self.timeout, async {
            let mut bytes = Zeroizing::new(Vec::with_capacity(declared.min(limit)));
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| e.without_url().to_string())?
            {
                if chunk.len() > limit.saturating_sub(bytes.len()) {
                    return Err("authorization response exceeds byte limit".into());
                }
                let needed = bytes.len() + chunk.len();
                if needed > bytes.capacity() {
                    // Grow by hand: `Vec` would move the bytes to a new
                    // buffer and free the old one without wiping it.
                    let mut grown = Zeroizing::new(Vec::with_capacity(
                        needed.max(bytes.capacity().saturating_mul(2)).min(limit),
                    ));
                    grown.extend_from_slice(&bytes);
                    bytes = grown;
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        })
        .await
        .map_err(|_| "authorization body deadline exceeded".to_owned())?
    }
}

#[derive(Debug)]
struct PolicyResolver {
    policy: NetworkPolicy,
}

impl reqwest::dns::Resolve for PolicyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        Box::pin(async move {
            let addresses = policy.resolve(name.as_str(), 0).await?;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The IPv4 address an IPv6 one stands for: an IPv4-mapped address
/// (`::ffff:0:0/96`), or one under the well-known NAT64 prefix
/// (`64:ff9b::/96`, RFC 6052), which DNS64 hands out on an IPv6-only network
/// for every IPv4-only host. Either is judged by the IPv4 address's rules.
/// The local-use NAT64 prefix (`64:ff9b:1::/48`, RFC 8215) is not: what it
/// translates to is the operator's own choice.
fn embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let s = ip.segments();
    (s[..6] == [0x64, 0xff9b, 0, 0, 0, 0]).then(|| {
        let [.., a, b, c, d] = ip.octets();
        Ipv4Addr::new(a, b, c, d)
    })
}

fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = embedded_ipv4(ip) {
                return public_address(IpAddr::V4(ip));
            }
            let s = ip.segments();
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8))
                && !(s[0] == 0x2002)
                && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn resolve_holds_every_answer_to_the_policy() {
        let open = NetworkPolicy::default();
        let strict = NetworkPolicy::public_only();
        assert_eq!(
            open.resolve("10.0.0.7", 443).await.unwrap(),
            [SocketAddr::from(([10, 0, 0, 7], 443))]
        );
        assert!(strict.resolve("10.0.0.7", 443).await.is_err());
        assert!(strict.resolve("[::ffff:10.0.0.7]", 443).await.is_err());
        // Loopback names stay on loopback, whatever DNS would say.
        assert_eq!(
            open.resolve("api.LOCALHOST.", 80).await.unwrap(),
            [SocketAddr::from(([127, 0, 0, 1], 80))]
        );
        assert!(strict.resolve("localhost", 80).await.is_err());
        assert_eq!(
            strict.resolve("1.1.1.1", 443).await.unwrap(),
            [SocketAddr::from(([1, 1, 1, 1], 443))]
        );
        // A policy that allows IPv6 loopback alone treats `localhost` consistently
        // across both `validate_url` and `resolve`.
        let v6_only = NetworkPolicy::public_only()
            .with_allowed_ranges(["::1/128".parse().unwrap()])
            .with_loopback_http(true);
        assert!(v6_only.validate_url("http://localhost/meta").is_ok());
        assert_eq!(
            v6_only.resolve("localhost", 80).await.unwrap(),
            [SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 80))]
        );
    }

    use super::*;

    #[test]
    fn internal_endpoints_are_an_operator_policy() {
        let normal = NetworkPolicy::default();
        for url in [
            "https://10.0.0.5/token",
            "http://127.0.0.1/token",
            "http://[::1]/token",
        ] {
            assert!(normal.validate_url(url).is_ok(), "{url}");
            assert!(
                NetworkPolicy::public_only().validate_url(url).is_err(),
                "{url}"
            );
        }
        for url in [
            "http://example.com",
            "file:///tmp/key",
            "javascript:alert(1)",
            "https://user:secret@example.com",
            "https://example.com/#token",
        ] {
            assert!(normal.validate_url(url).is_err(), "{url}");
        }
        for ip in [
            "0.0.0.0",
            "100.64.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "224.0.0.1",
            "::ffff:127.0.0.1",
            "2001:db8::1",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(!public_address(ip.parse().unwrap()), "{ip}");
        }
    }

    /// On an IPv6-only network, DNS64 answers for an IPv4-only host with its
    /// address under `64:ff9b::/96`. That is the host's public IPv4 address,
    /// and is reachable; a private one under the same prefix is still private,
    /// and the local-use prefix stays refused.
    #[test]
    fn a_nat64_address_is_judged_by_the_ipv4_address_inside() {
        let strict = NetworkPolicy::public_only();
        for public in ["64:ff9b::808:808", "64:ff9b::1.1.1.1"] {
            assert!(public_address(public.parse().unwrap()), "{public}");
            assert!(
                strict.validate_url(&format!("https://[{public}]/")).is_ok(),
                "{public}"
            );
        }
        for internal in [
            "64:ff9b::a00:1",     // 10.0.0.1
            "64:ff9b::7f00:1",    // 127.0.0.1
            "64:ff9b::a9fe:a9fe", // 169.254.169.254, cloud metadata
            "64:ff9b:1::808:808", // the local-use prefix
            "64:ff9b:0:0:1::808", // outside the /96
        ] {
            assert!(!public_address(internal.parse().unwrap()), "{internal}");
        }
        let policy =
            NetworkPolicy::public_only().with_allowed_ranges(["10.42.0.0/16".parse().unwrap()]);
        assert!(policy.validate_url("https://[64:ff9b::a2a:5]/").is_ok());
    }

    /// A secret body that arrives in many chunks, with no length declared,
    /// grows through several buffers and comes out whole; one past the
    /// limit is still refused.
    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    #[tokio::test]
    async fn a_secret_body_is_read_whole_across_chunks() {
        use axum::{Router, body::Body, routing::get};
        let chunks: Vec<Vec<u8>> = (0u8..64).map(|i| vec![i; 1000]).collect();
        let expected: Vec<u8> = chunks.concat();
        let app = Router::new().route(
            "/",
            get(move || {
                let chunks = chunks.clone();
                async move {
                    Body::from_stream(futures::stream::iter(
                        chunks.into_iter().map(Ok::<_, std::io::Error>),
                    ))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let policy = NetworkPolicy::default();
        let http = policy.http_client().unwrap();
        let response = policy.send(&http, http.get(&url)).await.unwrap();
        assert_eq!(response.content_length(), None, "streamed, no length");
        assert_eq!(*policy.secret_body(response).await.unwrap(), expected);

        let small = NetworkPolicy::default().with_max_response_bytes(10_000);
        let response = small.send(&http, http.get(&url)).await.unwrap();
        assert!(
            small
                .secret_body(response)
                .await
                .unwrap_err()
                .contains("byte limit")
        );
        task.abort();
    }

    /// The escape hatch from public-only egress is a named range, not the whole
    /// reserved space. A deployment that accepts untrusted endpoint URLs *and*
    /// runs one internal authorization server should not have to choose between
    /// SSRF exposure and not working.
    #[test]
    fn a_named_internal_range_does_not_reopen_the_rest() {
        let policy =
            NetworkPolicy::public_only().with_allowed_ranges(["10.42.0.0/16".parse().unwrap()]);
        assert!(policy.validate_url("https://10.42.0.5/token").is_ok());
        for url in [
            "https://10.43.0.5/token",                   // a neighbouring /16
            "https://169.254.169.254/latest/meta-data/", // cloud metadata
            "https://127.0.0.1/token",
            "https://[fd00::1]/token",
            "https://[::ffff:10.43.0.5]/token", // the same neighbour, mapped
        ] {
            assert!(policy.validate_url(url).is_err(), "{url}");
        }
        // Widening the address policy must not widen the scheme policy.
        assert!(policy.validate_url("http://10.42.0.5/token").is_err());
        // A mapped form of an allowed address reads as that address.
        assert!(
            policy
                .validate_url("https://[::ffff:10.42.0.5]/token")
                .is_ok()
        );
    }

    /// The allowlist has to reach the resolver too, or a hostname pointing into
    /// the named range still fails at connect time. Exercised through a real
    /// request, because the resolver is only installed on SDK-built clients.
    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    #[tokio::test]
    async fn an_allowed_range_is_reachable_by_name() {
        use axum::{Router, routing::get};
        let app = Router::new().route("/meta", get(|| async { "{}" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let refused = NetworkPolicy::public_only();
        let policy = refused
            .clone()
            .with_allowed_ranges(["127.0.0.0/8".parse().unwrap()])
            .with_loopback_http(true);
        let http = policy.http_client().unwrap();
        let url = format!("http://localhost:{port}/meta");
        let response = policy.send(&http, http.get(&url)).await.unwrap();
        assert!(response.status().is_success());
        // And the same name is still refused without the range.
        let http = refused.http_client().unwrap();
        assert!(refused.send(&http, http.get(&url)).await.is_err());
        task.abort();
    }

    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    #[tokio::test]
    async fn defaults_do_not_follow_redirects_and_bound_bodies() {
        use axum::{Router, response::Redirect, routing::get};
        let app = Router::new()
            .route("/redirect", get(|| async { Redirect::temporary("/body") }))
            .route("/body", get(|| async { "0123456789" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let policy = NetworkPolicy::default().with_max_response_bytes(4);
        let http = policy.http_client().unwrap();
        let redirect = policy
            .send(&http, http.get(format!("{base}/redirect")))
            .await
            .unwrap();
        assert!(redirect.status().is_redirection());
        let body = policy
            .send(&http, http.get(format!("{base}/body")))
            .await
            .unwrap();
        assert!(policy.body(body).await.unwrap_err().contains("byte limit"));
        task.abort();
    }

    /// A proxy resolves the host past the policy's resolver, so no policy
    /// client uses one, including a customized client whose closure adds one.
    #[cfg(any(
        feature = "http-jwks",
        feature = "oauth-client",
        feature = "introspection"
    ))]
    #[tokio::test]
    async fn a_customized_client_does_not_use_a_proxy() {
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", target.local_addr().unwrap());
        let served = tokio::spawn(async move {
            axum::serve(target, Router::new().route("/", get(|| async { "direct" })))
                .await
                .unwrap();
        });
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let proxied = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&proxied);
        let proxy_task = tokio::spawn(async move {
            while let Ok((stream, _)) = proxy.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });

        let policy = NetworkPolicy::default();
        let http = policy
            .build_http_client(|builder| builder.proxy(reqwest::Proxy::all(&proxy_url).unwrap()))
            .unwrap();
        let response = policy.send(&http, http.get(&base)).await.unwrap();
        assert_eq!(policy.body(response).await.unwrap(), b"direct");
        assert_eq!(
            proxied.load(Ordering::SeqCst),
            0,
            "the request went through the proxy"
        );
        served.abort();
        proxy_task.abort();
    }

    #[test]
    fn permits_ip_evaluates_public_private_mapped_and_allowed_ranges() {
        let strict = NetworkPolicy::public_only();
        assert!(strict.permits_ip("93.184.216.34".parse().unwrap()));
        assert!(strict.permits_ip("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()));
        assert!(!strict.permits_ip("127.0.0.1".parse().unwrap()));
        assert!(!strict.permits_ip("10.0.0.1".parse().unwrap()));
        assert!(!strict.permits_ip("169.254.169.254".parse().unwrap()));
        assert!(!strict.permits_ip("::ffff:10.0.0.1".parse().unwrap()));
        assert!(!strict.permits_ip("64:ff9b::a9fe:a9fe".parse().unwrap()));
        assert!(!strict.permits_ip("::1".parse().unwrap()));

        let open = NetworkPolicy::default();
        assert!(open.permits_ip("127.0.0.1".parse().unwrap()));
        assert!(open.permits_ip("169.254.169.254".parse().unwrap()));

        let allowed = strict.with_allowed_ranges(["10.42.0.0/16".parse().unwrap()]);
        assert!(allowed.permits_ip("10.42.1.2".parse().unwrap()));
        assert!(allowed.permits_ip("::ffff:10.42.1.2".parse().unwrap()));
        assert!(!allowed.permits_ip("10.43.1.2".parse().unwrap()));
    }

    #[tokio::test]
    async fn cloud_metadata_hostnames_are_blocked_when_public_only() {
        let strict = NetworkPolicy::public_only();
        let open = NetworkPolicy::default();
        for host in [
            "metadata",
            "metadata.",
            "METADATA",
            "metadata.google.internal",
            "metadata.google.internal.",
            "Metadata.Google.Internal",
            "metadata.azure.internal",
            "metadata.azure.internal.",
        ] {
            let url = format!("https://{host}/computeMetadata/v1/");
            assert!(
                strict.validate_url(&url).is_err(),
                "public_only must reject {url}"
            );
            assert!(
                strict.resolve(host, 443).await.is_err(),
                "public_only resolve must reject {host}"
            );
            assert!(
                open.validate_url(&url).is_ok(),
                "default policy allows non-public operator hosts like {url}"
            );
        }
    }
}
