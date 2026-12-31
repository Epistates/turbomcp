//! Authorization-server discovery: RFC 9728 Protected Resource Metadata and
//! RFC 8414 / OpenID Connect authorization-server metadata, with the MCP
//! spec's mandatory endpoint priority order and validation rules.

use serde::Deserialize;
use url::Url;

use super::OAuthClientError;

/// RFC 9728 Protected Resource Metadata — what an MCP server publishes to
/// point clients at its authorization server(s).
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct ProtectedResourceMetadata {
    /// The resource identifier (the MCP server's canonical URI).
    pub resource: String,
    /// At least one authorization-server issuer URL (MCP MUST).
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    /// The minimal scope set for basic functionality.
    #[serde(default)]
    pub scopes_supported: Option<Vec<String>>,
    /// DPoP JWS algorithms supported by the resource server (RFC 9449 §7.1).
    #[serde(default)]
    pub dpop_signing_alg_values_supported: Option<Vec<String>>,
    /// Whether the resource server requires DPoP-bound access tokens
    /// (RFC 9728 §2).
    #[serde(default)]
    pub dpop_bound_access_tokens_required: Option<bool>,
}

/// RFC 8414 / OIDC authorization-server metadata (the subset MCP flows use).
#[derive(Debug, Clone, Deserialize)]
#[non_exhaustive]
pub struct AuthorizationServerMetadata {
    /// The issuer identifier. MUST equal the issuer the document was
    /// discovered for (validated in [`discover_authorization_server_with`]).
    pub issuer: String,
    /// The authorization endpoint. Empty when the server serves no grant
    /// that uses one (an ID-JAG-only server, say).
    #[serde(default)]
    pub authorization_endpoint: String,
    /// The token endpoint.
    pub token_endpoint: String,
    /// RFC 7591 Dynamic Client Registration endpoint, when supported.
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    /// PKCE methods. Its *absence* means no PKCE — MCP clients MUST refuse.
    #[serde(default)]
    pub code_challenge_methods_supported: Option<Vec<String>>,
    /// Whether the AS accepts Client ID Metadata Document client ids.
    #[serde(default)]
    pub client_id_metadata_document_supported: Option<bool>,
    /// RFC 9207: the AS includes `iss` in authorization responses.
    #[serde(default)]
    pub authorization_response_iss_parameter_supported: Option<bool>,
    /// How the AS accepts client credentials at the token endpoint
    /// (`client_secret_basic`, `client_secret_post`, `none`, …). RFC 8414
    /// §2: absent means `client_secret_basic`.
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
    /// Scopes the AS can grant.
    #[serde(default)]
    pub scopes_supported: Option<Vec<String>>,
    /// The grant types the AS accepts (RFC 8414 §2).
    #[serde(default)]
    pub grant_types_supported: Option<Vec<String>>,
    /// Authorization grant profiles the AS accepts, such as the ID-JAG
    /// profile of Enterprise-Managed Authorization
    /// ([`ID_JAG_PROFILE`](super::ID_JAG_PROFILE)).
    #[serde(default)]
    pub authorization_grant_profiles_supported: Option<Vec<String>>,
    /// DPoP JWS signing algorithms supported by the authorization server
    /// (RFC 9449 §5.1).
    #[serde(default)]
    pub dpop_signing_alg_values_supported: Option<Vec<String>>,
}

/// Fetch Protected Resource Metadata: from the challenge's
/// `resource_metadata` URL when present, else the RFC 9728 well-known
/// fallbacks in spec order (path-inserted, then root).
///
/// Under [`NetworkPolicy::public_only`](crate::NetworkPolicy::public_only),
/// as the engines default to: these URLs come from a server, and a
/// private-address fetch is how a hostile one reaches the inside network.
/// `http` is used as given, so unless the policy built it, a host name that
/// resolves to a private address gets through;
/// [`discover_protected_resource_with`] closes that.
///
/// # Errors
/// [`OAuthClientError::Discovery`] when no document can be fetched or parsed.
#[deprecated(
    since = "4.0.0-beta.3",
    note = "use `discover_protected_resource_with`, whose client checks every DNS answer"
)]
pub async fn discover_protected_resource(
    http: &reqwest::Client,
    resource_url: &str,
    challenge_metadata_url: Option<&str>,
) -> Result<ProtectedResourceMetadata, OAuthClientError> {
    discover_protected_resource_with_policy(
        http,
        resource_url,
        challenge_metadata_url,
        &crate::NetworkPolicy::public_only(),
    )
    .await
}

/// Fetch Protected Resource Metadata (RFC 9728): from the challenge's
/// `resource_metadata` URL when present, else the well-known fallbacks in
/// spec order (path-inserted, then root), under the policy `http` was built
/// with, which checks every URL and every DNS answer.
///
/// These URLs come from a server, and a private-address fetch is how a
/// hostile one reaches the inside network: build `http` with
/// [`PolicyHttpClient::public_only`](crate::PolicyHttpClient::public_only)
/// unless every server it may be pointed at is one you run.
///
/// # Errors
/// [`OAuthClientError::Discovery`] when no document can be fetched or parsed.
pub async fn discover_protected_resource_with(
    http: &crate::PolicyHttpClient,
    resource_url: &str,
    challenge_metadata_url: Option<&str>,
) -> Result<ProtectedResourceMetadata, OAuthClientError> {
    discover_protected_resource_with_policy(
        http.client(),
        resource_url,
        challenge_metadata_url,
        http.policy(),
    )
    .await
}

/// Fetch Protected Resource Metadata (RFC 9728): from the challenge's
/// `resource_metadata` URL when present, else the well-known fallbacks in
/// spec order (path-inserted, then root), under the policy `http` was built
/// with, which checks every URL and every DNS answer.
///
/// Relative `resource_metadata` URLs are resolved against `resource_url`
/// before scheme, origin, and policy checks. When `fallback_on_404` is `true`
/// and an advertised `resource_metadata` URL returns HTTP 404, well-known
/// candidates are tried as a fallback (any fetched document whose `resource`
/// mismatches `resource_url` is still hard-rejected).
///
/// # Errors
/// [`OAuthClientError::Discovery`] when no document can be fetched or parsed.
pub async fn discover_protected_resource_with_fallback(
    http: &crate::PolicyHttpClient,
    resource_url: &str,
    challenge_metadata_url: Option<&str>,
    fallback_on_404: bool,
) -> Result<ProtectedResourceMetadata, OAuthClientError> {
    discover_protected_resource_with_options(
        http.client(),
        resource_url,
        challenge_metadata_url,
        http.policy(),
        fallback_on_404,
    )
    .await
}

pub(crate) async fn discover_protected_resource_with_policy(
    http: &reqwest::Client,
    resource_url: &str,
    challenge_metadata_url: Option<&str>,
    policy: &crate::NetworkPolicy,
) -> Result<ProtectedResourceMetadata, OAuthClientError> {
    discover_protected_resource_with_options(
        http,
        resource_url,
        challenge_metadata_url,
        policy,
        false,
    )
    .await
}

pub(crate) async fn discover_protected_resource_with_options(
    http: &reqwest::Client,
    resource_url: &str,
    challenge_metadata_url: Option<&str>,
    policy: &crate::NetworkPolicy,
    fallback_on_404: bool,
) -> Result<ProtectedResourceMetadata, OAuthClientError> {
    // Clients "MUST ... use the resource metadata URL from the parsed
    // WWW-Authenticate headers when present; otherwise, they MUST fall back to
    // constructing and requesting the well-known URIs". Relative URLs are
    // resolved against `resource_url` via `Url::join` before scheme, origin,
    // and policy checks. What makes a document trustworthy is the RFC 9728
    // §3.3 check below that it names this resource, and the fetch runs under
    // the network policy like every other, so a server can't aim it at a
    // private address. Off the resource's origin it must also be HTTPS.
    let mut advertised: Option<String> = None;
    let candidates: Vec<String> = match challenge_metadata_url {
        Some(raw) => {
            let resolved = resolve_resource_metadata_url(resource_url, raw)?;
            advertised = Some(resolved.clone());
            vec![resolved]
        }
        None => protected_resource_wellknown_candidates(resource_url)?,
    };

    let mut last_error = String::from("no candidate URLs");
    let mut try_fallback = false;
    for candidate in &candidates {
        match fetch_json::<ProtectedResourceMetadata>(http, candidate, policy).await {
            Ok(meta) => return validate_protected_resource_metadata(meta, candidate, resource_url),
            Err(FetchError::NotFound) if advertised.is_some() && fallback_on_404 => {
                last_error = format!("{candidate}: HTTP 404 Not Found");
                try_fallback = true;
            }
            Err(e) => last_error = format!("{candidate}: {e}"),
        }
    }

    if try_fallback {
        let fallbacks = protected_resource_wellknown_candidates(resource_url)?;
        for candidate in &fallbacks {
            if advertised.as_deref() == Some(candidate.as_str()) {
                continue;
            }
            match fetch_json::<ProtectedResourceMetadata>(http, candidate, policy).await {
                Ok(meta) => {
                    return validate_protected_resource_metadata(meta, candidate, resource_url);
                }
                Err(e) => last_error = format!("{candidate}: {e}"),
            }
        }
    }

    Err(OAuthClientError::Discovery(format!(
        "protected resource metadata unavailable ({last_error})"
    )))
}

fn resolve_resource_metadata_url(
    resource_url: &str,
    raw: &str,
) -> Result<String, OAuthClientError> {
    let base = Url::parse(resource_url)
        .map_err(|e| OAuthClientError::Discovery(format!("invalid resource URL: {e}")))?;
    let resolved = base
        .join(raw)
        .map_err(|_| OAuthClientError::Discovery("invalid resource_metadata URL".into()))?;
    if !resolved.username().is_empty()
        || resolved.password().is_some()
        || resolved.fragment().is_some()
    {
        return Err(OAuthClientError::InsecureUrl {
            what: "the challenge's resource_metadata URL".into(),
            url: crate::network::sanitize_url_for_debug(resolved.as_str()),
        });
    }
    let resolved_str = resolved.to_string();
    if !same_origin(&resolved_str, resource_url) {
        require_secure_url(&resolved_str, "the challenge's resource_metadata URL")?;
    }
    Ok(resolved_str)
}

fn validate_protected_resource_metadata(
    meta: ProtectedResourceMetadata,
    candidate: &str,
    resource_url: &str,
) -> Result<ProtectedResourceMetadata, OAuthClientError> {
    if meta.authorization_servers.is_empty() {
        return Err(OAuthClientError::Discovery(format!(
            "protected resource metadata at {candidate} lists no authorization_servers"
        )));
    }
    // RFC 9728 §3.3: the `resource` in the document MUST be the
    // resource the client is actually accessing. Skipping this
    // check is what turns a hostile or hijacked metadata document
    // into an account-takeover: it can name *any* authorization
    // server, and a client that doesn't compare will happily go
    // authorize against the attacker's and hand over the token it
    // gets back. The `resource` parameter we send is taken from
    // this document too, so an unchecked mismatch also requests a
    // token audienced for something else entirely.
    if !same_resource(&meta.resource, resource_url) {
        return Err(OAuthClientError::Discovery(format!(
            "protected resource metadata at {candidate} declares resource {:?}, \
             which is not the server being accessed ({resource_url}); refusing to \
             authorize against an authorization server chosen by a document that \
             is not about this resource",
            meta.resource,
        )));
    }
    // The document names where the user will be sent to authorize.
    // A plaintext entry or query-bearing issuer is refused now, so the caller
    // never gets a metadata document it might act on.
    for issuer in &meta.authorization_servers {
        require_issuer_url(issuer, "an advertised authorization server")?;
    }
    Ok(meta)
}

/// Refuse a URL the flow would carry credentials over unless it is HTTPS, or
/// plaintext to a loopback host.
///
/// The authorization spec makes this a MUST twice over: "all authorization
/// server endpoints MUST be served over HTTPS", and "all redirect URIs MUST be
/// either `localhost` or use HTTPS". Without it, a hostile or hijacked metadata
/// document can name a plaintext authorization server and the whole exchange —
/// the authorization request, the PKCE verifier, the code, the client secret,
/// and the issued token — crosses the network in the clear.
///
/// **Loopback is the one deviation**, and it is deliberate. The spec grants it
/// for redirect URIs, RFC 8252 builds native-app flows on it, and every local
/// authorization server (including the conformance harness's) is plaintext
/// `127.0.0.1`. Extending it to the endpoint rules keeps development and
/// testing working while remote plaintext stays refused, which is where the
/// attack actually lives.
pub(crate) fn require_secure_url(url: &str, what: &str) -> Result<(), OAuthClientError> {
    let insecure = || OAuthClientError::InsecureUrl {
        what: what.to_owned(),
        url: url.to_owned(),
    };
    let parsed = Url::parse(url).map_err(|_| insecure())?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(insecure());
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback(&parsed) => Ok(()),
        _ => Err(insecure()),
    }
}

/// Refuse an authorization server issuer identifier unless it passes
/// [`require_secure_url`] and carries no query component (RFC 8414 §2:
/// "no query or fragment components").
pub(crate) fn require_issuer_url(url: &str, what: &str) -> Result<(), OAuthClientError> {
    require_secure_url(url, what)?;
    let parsed = Url::parse(url).map_err(|_| OAuthClientError::InsecureUrl {
        what: what.to_owned(),
        url: crate::network::sanitize_url_for_debug(url),
    })?;
    if parsed.query().is_some() {
        return Err(OAuthClientError::Discovery(format!(
            "{what} must not contain a query component"
        )));
    }
    Ok(())
}

/// Whether `url`'s host is the loopback interface. `localhost` and anything
/// under it are reserved for loopback by RFC 6761, alongside the literal
/// addresses.
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Scheme, host and port, compared case-insensitively.
fn origin(u: &Url) -> (String, String, Option<u16>) {
    (
        u.scheme().to_ascii_lowercase(),
        u.host_str().unwrap_or_default().to_ascii_lowercase(),
        u.port_or_known_default(),
    )
}

/// Whether two URLs share an origin; an unparseable one shares nothing.
pub(crate) fn same_origin(a: &str, b: &str) -> bool {
    matches!((Url::parse(a), Url::parse(b)), (Ok(a), Ok(b)) if origin(&a) == origin(&b))
}

/// Whether a metadata document's `resource` covers the server at `url`.
///
/// Origin must match exactly — scheme, host, port — because that is what stops
/// a document from pointing at somebody else's authorization server. The path
/// is a *containment* check rather than equality: RFC 9728's fallback order
/// tries the path-inserted well-known URL and then the root one, and the root
/// document legitimately declares the origin (`https://host`) as the resource
/// while the endpoint being accessed is `https://host/mcp`. Requiring equality
/// there would reject a correctly configured server for using the fallback the
/// RFC defines.
///
/// Containment is checked at a segment boundary, so a document for
/// `https://host/mcp` does not vouch for `https://host/mcp-evil`.
fn same_resource(declared: &str, url: &str) -> bool {
    let (Ok(declared), Ok(url)) = (Url::parse(declared), Url::parse(url)) else {
        // An unparseable identifier is not something to wave through.
        return false;
    };
    if origin(&declared) != origin(&url) {
        return false;
    }
    let declared_path = declared.path().trim_end_matches('/');
    let url_path = url.path().trim_end_matches('/');
    declared_path.is_empty()
        || url_path == declared_path
        || url_path
            .strip_prefix(declared_path)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The RFC 9728 well-known URLs for `resource_url`, in the spec's fallback
/// order: path-inserted (`/.well-known/oauth-protected-resource/<path>`)
/// first when the resource has a path, then the root document.
fn protected_resource_wellknown_candidates(
    resource_url: &str,
) -> Result<Vec<String>, OAuthClientError> {
    let url = Url::parse(resource_url)
        .map_err(|e| OAuthClientError::Discovery(format!("invalid resource URL: {e}")))?;
    let origin = format!(
        "{}://{}",
        url.scheme(),
        url.host_str().map_or_else(String::new, |h| {
            url.port()
                .map_or_else(|| h.to_owned(), |p| format!("{h}:{p}"))
        })
    );
    let mut out = Vec::new();
    let path = url.path().trim_end_matches('/');
    if !path.is_empty() {
        out.push(format!(
            "{origin}/.well-known/oauth-protected-resource{path}"
        ));
    }
    out.push(format!("{origin}/.well-known/oauth-protected-resource"));
    Ok(out)
}

/// Discover authorization-server metadata for `issuer`, trying the spec's
/// endpoint priority order, and validate it (document `issuer` MUST equal the
/// issuer used to build the URL; PKCE support MUST be advertised).
///
/// # Errors
/// [`OAuthClientError::Discovery`] when no valid document is found;
/// [`OAuthClientError::PkceUnsupported`] when the metadata omits
/// `code_challenge_methods_supported` (the MCP MUST-refuse rule).
///
/// Under [`NetworkPolicy::public_only`](crate::NetworkPolicy::public_only),
/// as the engines default to. `http` is used as given, so unless the policy
/// built it, a host name that resolves to a private address gets through;
/// [`discover_authorization_server_with`] closes that.
#[deprecated(
    since = "4.0.0-beta.3",
    note = "use `discover_authorization_server_with`, whose client checks every DNS answer"
)]
pub async fn discover_authorization_server(
    http: &reqwest::Client,
    issuer: &str,
) -> Result<AuthorizationServerMetadata, OAuthClientError> {
    discover_authorization_server_with_policy(http, issuer, &crate::NetworkPolicy::public_only())
        .await
}

/// Discover authorization-server metadata for `issuer`, trying the spec's
/// endpoint priority order, and validate it (document `issuer` MUST equal the
/// issuer used to build the URL; PKCE support MUST be advertised), under the
/// policy `http` was built with, which checks every URL and every DNS answer.
/// The issuer comes from a resource's metadata, which a server chose: build
/// `http` with
/// [`PolicyHttpClient::public_only`](crate::PolicyHttpClient::public_only)
/// unless every server it may be pointed at is one you run.
///
/// # Errors
/// [`OAuthClientError::Discovery`] when no valid document is found;
/// [`OAuthClientError::PkceUnsupported`] when the metadata omits
/// `code_challenge_methods_supported` (the MCP MUST-refuse rule).
pub async fn discover_authorization_server_with(
    http: &crate::PolicyHttpClient,
    issuer: &str,
) -> Result<AuthorizationServerMetadata, OAuthClientError> {
    discover_authorization_server_with_policy(http.client(), issuer, http.policy()).await
}

pub(crate) async fn discover_authorization_server_with_policy(
    http: &reqwest::Client,
    issuer: &str,
    policy: &crate::NetworkPolicy,
) -> Result<AuthorizationServerMetadata, OAuthClientError> {
    let meta = fetch_authorization_server(http, issuer, policy).await?;
    // The authorization-code flow needs the authorization endpoint the
    // metadata may leave out for other grants.
    if meta.authorization_endpoint.is_empty() {
        return Err(OAuthClientError::Discovery(format!(
            "authorization server {issuer} names no authorization_endpoint"
        )));
    }
    // MCP MUST: no advertised PKCE ⇒ refuse to proceed.
    let has_pkce = meta
        .code_challenge_methods_supported
        .as_ref()
        .is_some_and(|m| m.iter().any(|method| method == "S256"));
    if !has_pkce {
        return Err(OAuthClientError::PkceUnsupported);
    }
    Ok(meta)
}

/// Discover `resource`'s authorization server, which must be `issuer`: its
/// RFC 9728 document (from the challenge's `resource_metadata` when given)
/// has to name `issuer` among its authorization servers, and then `issuer`'s
/// validated metadata is fetched.
///
/// The pin is what keeps a client secret (and, for token exchange, the
/// caller's token) away from an authorization server the *resource* chose:
/// the resource's metadata is not something these credentials can trust, and
/// "clients MUST NOT reuse client credentials from a different authorization
/// server". A resource naming another server is
/// [`OAuthClientError::IssuerChanged`], before anything is sent to it.
pub(crate) async fn discover_with_policy(
    http: &reqwest::Client,
    resource: &str,
    issuer: &str,
    challenge: Option<&super::challenge::BearerChallenge>,
    policy: &crate::NetworkPolicy,
) -> Result<super::flow::Discovered, OAuthClientError> {
    let resource = discover_protected_resource_with_policy(
        http,
        resource,
        challenge.and_then(|c| c.resource_metadata.as_deref()),
        policy,
    )
    .await?;
    let Some(named) = resource
        .authorization_servers
        .iter()
        .find(|named| same_issuer(named, issuer))
        .cloned()
    else {
        return Err(OAuthClientError::IssuerChanged {
            expected: issuer.to_owned(),
            discovered: resource.authorization_servers.join(", "),
        });
    };
    // The identifier the resource names is the one the well-known URL is
    // built from, so it's the one the metadata's `issuer` must be identical
    // to; the operator's pin only has to name the same server.
    let server = fetch_authorization_server(http, &named, policy).await?;
    Ok(super::flow::Discovered { resource, server })
}

/// Whether an issuer an operator configured (a pin, a preregistration) names
/// the same server as one a document gives. This compares strings, with one
/// allowance for what a person types: a root issuer with and without its `/`
/// (`https://as.example` and `https://as.example/`), which URL serialization
/// itself disagrees on. A path issuer must match exactly: `https://as.example/t/`
/// and `https://as.example/t` are different issuers. The metadata's own
/// `issuer` gets no allowance (see [`fetch_authorization_server`]).
pub(crate) fn same_issuer(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let root = |s: &str| {
        url::Url::parse(s)
            .ok()
            .filter(|u| u.path() == "/" && u.query().is_none() && u.fragment().is_none())
            .map(|u| u.origin().ascii_serialization())
    };
    matches!((root(a), root(b)), (Some(x), Some(y)) if x == y)
}

/// Fetch and validate `issuer`'s metadata: the document's `issuer` "MUST be
/// identical" to the one its well-known URL was built from, or "the client
/// MUST NOT use the metadata" (RFC 8414 §3.3; authorization server discovery,
/// 2026-07-28), and every endpoint it names must be HTTPS. What a
/// particular grant further requires (PKCE, a grant profile) is the caller's
/// to check.
pub(crate) async fn fetch_authorization_server(
    http: &reqwest::Client,
    issuer: &str,
    policy: &crate::NetworkPolicy,
) -> Result<AuthorizationServerMetadata, OAuthClientError> {
    // Before anything is fetched: an issuer we would talk to in the clear or
    // one carrying a query string is refused outright, rather than after its
    // metadata has been read and trusted.
    require_issuer_url(issuer, "the authorization server issuer")?;
    let candidates = authorization_server_wellknown_candidates(issuer)?;
    let mut last_error = String::from("no candidate URLs");
    for candidate in &candidates {
        match fetch_json::<AuthorizationServerMetadata>(http, candidate, policy).await {
            Ok(meta) => {
                validate_authorization_server_metadata(issuer, &meta)?;
                return Ok(meta);
            }
            Err(e) => last_error = format!("{candidate}: {e}"),
        }
    }
    Err(OAuthClientError::Discovery(format!(
        "authorization server metadata unavailable ({last_error})"
    )))
}

fn validate_authorization_server_metadata(
    issuer: &str,
    meta: &AuthorizationServerMetadata,
) -> Result<(), OAuthClientError> {
    // RFC 8414 §3.3 / OIDC Discovery §4.3: reject impersonation.
    // Identical means identical: `https://as.example/` is not the
    // issuer `https://as.example` asked for, and `https://as.example:443`
    // is preserved verbatim.
    if meta.issuer != issuer {
        return Err(OAuthClientError::Discovery(format!(
            "authorization server metadata issuer mismatch: document says {}, expected {issuer}",
            meta.issuer
        )));
    }
    // An HTTPS issuer can still hand back plaintext endpoints, and
    // those are where the credentials actually go — so each is
    // checked on its own rather than inferred from the issuer.
    if !meta.authorization_endpoint.is_empty() {
        require_secure_url(&meta.authorization_endpoint, "the authorization endpoint")?;
    }
    require_secure_url(&meta.token_endpoint, "the token endpoint")?;
    if let Some(registration) = &meta.registration_endpoint {
        require_secure_url(registration, "the registration endpoint")?;
    }
    Ok(())
}

/// The metadata endpoints for `issuer` in the MCP-mandated priority order.
///
/// With a path component: OAuth path-insertion, OIDC path-insertion, OIDC
/// path-appending. Without: OAuth, then OIDC.
fn authorization_server_wellknown_candidates(
    issuer: &str,
) -> Result<Vec<String>, OAuthClientError> {
    let url = Url::parse(issuer)
        .map_err(|e| OAuthClientError::Discovery(format!("invalid issuer URL: {e}")))?;
    let origin = format!(
        "{}://{}",
        url.scheme(),
        url.host_str().map_or_else(String::new, |h| {
            url.port()
                .map_or_else(|| h.to_owned(), |p| format!("{h}:{p}"))
        })
    );
    let path = url.path().trim_end_matches('/');
    Ok(if path.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
            format!("{origin}/.well-known/openid-configuration{path}"),
            format!("{origin}{path}/.well-known/openid-configuration"),
        ]
    })
}

enum FetchError {
    NotFound,
    Other(String),
}

impl core::fmt::Display for FetchError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotFound => f.write_str("HTTP 404 Not Found"),
            Self::Other(msg) => f.write_str(msg),
        }
    }
}

async fn fetch_json<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    url: &str,
    policy: &crate::NetworkPolicy,
) -> Result<T, FetchError> {
    let resp = policy
        .send(http, http.get(url).header("accept", "application/json"))
        .await
        .map_err(FetchError::Other)?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(FetchError::NotFound);
    }
    if !resp.status().is_success() {
        return Err(FetchError::Other(format!("HTTP {}", resp.status())));
    }
    let body = policy.body(resp).await.map_err(FetchError::Other)?;
    serde_json::from_slice(&body).map_err(|e| FetchError::Other(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server-chosen metadata URL at a private address is refused both
    /// ways: by beta.2's helper with any client, and by its successor through
    /// a public-only policy client (whose DNS checks also cover a host name
    /// that resolves to one).
    #[tokio::test]
    async fn a_private_metadata_url_is_refused_either_way() {
        let private = Some("https://10.0.0.7/.well-known/oauth-protected-resource");
        #[allow(deprecated)]
        let old = discover_protected_resource(
            &reqwest::Client::new(),
            "https://mcp.example/mcp",
            private,
        )
        .await;
        assert!(old.is_err(), "{old:?}");
        let http = crate::PolicyHttpClient::public_only().unwrap();
        let new = discover_protected_resource_with(&http, "https://mcp.example/mcp", private).await;
        assert!(new.is_err(), "{new:?}");
    }

    /// The whole point: a remote plaintext endpoint is refused. Without this,
    /// a hijacked metadata document can name `http://evil.example` and the
    /// authorization request, PKCE verifier, code, client secret, and issued
    /// token all cross the network readable.
    #[test]
    fn remote_plaintext_urls_are_refused() {
        for url in [
            "http://as.example.com",
            "http://as.example.com/token",
            "http://192.0.2.10/token",
            "http://[2001:db8::1]/token",
            // A loopback-looking name that is not loopback.
            "http://localhost.evil.example/token",
            "http://notlocalhost/token",
        ] {
            assert!(
                matches!(
                    require_secure_url(url, "the token endpoint"),
                    Err(OAuthClientError::InsecureUrl { .. })
                ),
                "{url} should have been refused"
            );
        }
    }

    /// HTTPS anywhere, and plaintext only to the loopback interface — the
    /// deviation that keeps native-app flows (RFC 8252) and every local
    /// authorization server working.
    #[test]
    fn https_and_loopback_are_allowed() {
        for url in [
            "https://as.example.com/token",
            "https://192.0.2.10/token",
            "http://localhost:7777/cb",
            "http://localhost./cb",
            "http://LOCALHOST:7777/cb",
            "http://app.localhost/cb",
            "http://127.0.0.1:3456/cb",
            "http://127.9.9.9/cb",
            "http://[::1]:7777/cb",
        ] {
            assert!(
                require_secure_url(url, "the redirect URI").is_ok(),
                "{url} should have been allowed"
            );
        }
    }

    /// A non-HTTP scheme is not a loophole. These parse fine and would
    /// otherwise fall through to whatever the caller does with the URL — the
    /// best-practices document names `javascript:`, `data:`, `file:`, and
    /// `vbscript:` specifically, because an authorization URL is one a client
    /// is expected to hand to a browser. Allowlisting `https` (plus loopback
    /// `http`) refuses all of them and anything else invented later, which is
    /// why the check is shaped that way rather than as a blocklist.
    #[test]
    fn other_schemes_and_junk_are_refused() {
        for url in [
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "file:///etc/passwd",
            "ftp://as.example.com/",
            "data:text/plain,hi",
            "not a url",
            "",
        ] {
            assert!(
                require_secure_url(url, "the issuer").is_err(),
                "{url:?} should have been refused"
            );
        }
    }

    #[test]
    fn resource_wellknown_order_prefers_path_insertion() {
        let c = protected_resource_wellknown_candidates("https://example.com/public/mcp").unwrap();
        assert_eq!(
            c,
            vec![
                "https://example.com/.well-known/oauth-protected-resource/public/mcp",
                "https://example.com/.well-known/oauth-protected-resource",
            ]
        );
        let c = protected_resource_wellknown_candidates("https://example.com").unwrap();
        assert_eq!(
            c,
            vec!["https://example.com/.well-known/oauth-protected-resource"]
        );
    }

    #[test]
    fn as_wellknown_order_matches_the_spec() {
        // With a path component: OAuth insertion, OIDC insertion, OIDC append.
        let c =
            authorization_server_wellknown_candidates("https://auth.example.com/tenant1").unwrap();
        assert_eq!(
            c,
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example.com/.well-known/openid-configuration/tenant1",
                "https://auth.example.com/tenant1/.well-known/openid-configuration",
            ]
        );
        // Without: OAuth, OIDC.
        let c = authorization_server_wellknown_candidates("https://auth.example.com").unwrap();
        assert_eq!(
            c,
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server",
                "https://auth.example.com/.well-known/openid-configuration",
            ]
        );
    }

    #[test]
    fn ports_survive_candidate_construction() {
        let c = authorization_server_wellknown_candidates("http://127.0.0.1:3456").unwrap();
        assert_eq!(
            c[0],
            "http://127.0.0.1:3456/.well-known/oauth-authorization-server"
        );
    }

    #[test]
    fn explicit_default_port_443_issuer_is_preserved_verbatim() {
        let issuer = "https://auth.example.com:443";
        assert!(require_issuer_url(issuer, "the issuer").is_ok());
        let candidates = authorization_server_wellknown_candidates(issuer).unwrap();
        assert_eq!(
            candidates,
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server",
                "https://auth.example.com/.well-known/openid-configuration",
            ]
        );
        let matching: AuthorizationServerMetadata = serde_json::from_value(serde_json::json!({
            "issuer": "https://auth.example.com:443",
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": "https://auth.example.com/token",
        }))
        .unwrap();
        assert!(validate_authorization_server_metadata(issuer, &matching).is_ok());

        let stripped: AuthorizationServerMetadata = serde_json::from_value(serde_json::json!({
            "issuer": "https://auth.example.com",
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": "https://auth.example.com/token",
        }))
        .unwrap();
        let err = validate_authorization_server_metadata(issuer, &stripped).unwrap_err();
        assert!(err.to_string().contains("issuer mismatch"), "{err}");
    }

    #[test]
    fn issuer_urls_reject_query_strings() {
        for bad in [
            "https://auth.example.com?tenant=1",
            "https://auth.example.com/tenant?foo=bar",
            "https://auth.example.com/tenant?",
            "http://127.0.0.1:8080?x=1",
        ] {
            let err = require_issuer_url(bad, "the issuer").unwrap_err();
            assert!(
                matches!(err, OAuthClientError::Discovery(ref m) if m.contains("query")),
                "{bad}: {err}"
            );
            assert!(
                !err.to_string().contains("foo=bar"),
                "query contents must not leak: {err}"
            );
        }
        assert!(require_issuer_url("https://auth.example.com/tenant", "the issuer").is_ok());
    }

    #[test]
    fn relative_resource_metadata_url_resolves_against_resource_url() {
        assert_eq!(
            resolve_resource_metadata_url(
                "https://mcp.example.com/app/mcp",
                "/.well-known/oauth-protected-resource",
            )
            .unwrap(),
            "https://mcp.example.com/.well-known/oauth-protected-resource"
        );
        assert_eq!(
            resolve_resource_metadata_url("https://mcp.example.com/app/mcp", "prm.json").unwrap(),
            "https://mcp.example.com/app/prm.json"
        );
        // Cross-origin plaintext or scheme-switching relative URLs are still refused.
        assert!(
            resolve_resource_metadata_url(
                "https://mcp.example.com/app/mcp",
                "http://evil.example/prm",
            )
            .is_err()
        );
        assert!(
            resolve_resource_metadata_url("https://mcp.example.com/app/mcp", "javascript:alert(1)")
                .is_err()
        );
        assert!(
            resolve_resource_metadata_url(
                "https://mcp.example.com/app/mcp",
                "/.well-known/prm#frag",
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn optional_404_fallback_uses_wellknown_but_never_overrides_resource_mismatch() {
        use axum::{Json, Router, http::StatusCode, routing::get};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let doc_base = base.clone();
        let app = Router::new()
            .route("/missing-prm", get(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/wrong-resource-prm",
                get(|| async {
                    Json(serde_json::json!({
                        "resource": "https://other.example/mcp",
                        "authorization_servers": ["https://as.other.example"],
                    }))
                }),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(move || {
                    let b = doc_base.clone();
                    async move {
                        Json(serde_json::json!({
                            "resource": format!("{b}/mcp"),
                            "authorization_servers": [b],
                        }))
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = crate::NetworkPolicy::default().policy_client().unwrap();
        let resource = format!("{base}/mcp");

        // Relative URL returning 404 fails when fallback is disabled.
        assert!(
            discover_protected_resource_with_fallback(
                &http,
                &resource,
                Some("/missing-prm"),
                false
            )
            .await
            .is_err()
        );
        // Same 404 falls back to well-known when enabled.
        let meta =
            discover_protected_resource_with_fallback(&http, &resource, Some("/missing-prm"), true)
                .await
                .expect("404 fallback should find well-known metadata");
        assert_eq!(meta.resource, resource);

        // A fetched document with mismatched `resource` is STILL hard-rejected even with fallback enabled.
        let err = discover_protected_resource_with_fallback(
            &http,
            &resource,
            Some("/wrong-resource-prm"),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("not the server being accessed"),
            "{err}"
        );
        server.abort();
    }
}
