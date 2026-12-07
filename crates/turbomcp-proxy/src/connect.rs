//! Opening the connection to an upstream.

use std::process::Stdio;
#[cfg(feature = "http")]
use std::sync::Arc;
use std::time::Duration;

use tokio::io::BufReader;
use turbomcp_client::{Client, ClientBuilder, ServerProcess};
use turbomcp_core::codec::DefaultCodec;
use turbomcp_service::io::LineTransport;

use crate::{Inherit, OutboundAuth, ProxyError, Upstream};

#[cfg(feature = "http")]
type Bearer = Arc<dyn turbomcp_transport_http::BearerSource>;

/// What an upstream connection presents.
#[cfg(feature = "http")]
pub(crate) enum Credential {
    None,
    /// One credential for every connection: the proxy's own.
    Shared(Bearer),
    /// A token exchanged per caller; the gateway's own (client credentials)
    /// for a connection acting for no caller.
    #[cfg(feature = "oauth")]
    Exchange {
        // Boxed: an authorization is far larger than the other variants.
        engine: Box<turbomcp_auth::client::MachineAuthorization>,
        scopes: Option<Vec<String>>,
    },
}

#[cfg(feature = "http")]
impl Credential {
    /// What `auth` presents to `upstream`, under `network` for any
    /// authorization server it has to reach.
    pub(crate) fn of(
        upstream: &Upstream,
        auth: &OutboundAuth,
        network: Option<&turbomcp_auth::NetworkPolicy>,
    ) -> Result<Self, ProxyError> {
        #[cfg(feature = "oauth")]
        let engine = |account: &crate::ServiceAccount| {
            let resource = upstream.resource().ok_or_else(|| {
                ProxyError::Config("OAuth credentials are for HTTP upstreams".into())
            })?;
            let engine = turbomcp_auth::client::MachineAuthorization::new(
                resource,
                account.issuer.clone(),
                account.credentials(),
            );
            match network {
                Some(policy) => engine
                    .with_network_policy(policy.clone())
                    .map_err(|e| ProxyError::Config(e.to_string())),
                None => Ok(engine),
            }
        };
        let _ = (upstream, network);
        Ok(match auth {
            OutboundAuth::None => Self::None,
            OutboundAuth::Static(token) => Self::Shared(Arc::new(token.clone())),
            #[cfg(feature = "oauth")]
            OutboundAuth::ClientCredentials(account) => {
                use turbomcp_transport_http::oauth::MachineSession;
                let mut session = MachineSession::client_credentials(engine(account)?);
                if let Some(scopes) = &account.scopes {
                    session = session.with_scopes(scopes.clone());
                }
                Self::Shared(Arc::new(session))
            }
            #[cfg(feature = "oauth")]
            OutboundAuth::TokenExchange(account) => Self::Exchange {
                engine: Box::new(engine(account)?),
                scopes: account.scopes.clone(),
            },
        })
    }

    /// The bearer source of one connection, acting for `subject`'s caller.
    fn for_link(&self, subject: Option<&crate::link::Subject>) -> Option<Bearer> {
        let _ = subject;
        match self {
            Self::None => None,
            Self::Shared(bearer) => Some(Arc::clone(bearer)),
            #[cfg(feature = "oauth")]
            Self::Exchange { engine, scopes } => {
                use turbomcp_transport_http::oauth::MachineSession;
                let mut session = match subject {
                    Some(slot) => MachineSession::token_exchange(
                        (**engine).clone(),
                        Arc::new(SlotSource(Arc::clone(slot))),
                    ),
                    None => MachineSession::client_credentials((**engine).clone()),
                };
                if let Some(scopes) = scopes {
                    session = session.with_scopes(scopes.clone());
                }
                Some(Arc::new(session))
            }
        }
    }
}

/// `headers` as an HTTP header map, refusing the `Mcp-*` headers the protocol
/// owns and hop-by-hop / framing headers that must not be forwarded.
#[cfg(feature = "http")]
fn header_map(
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<http::HeaderMap, String> {
    const BLOCKED: &[&str] = &[
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
        "host",
        "content-length",
    ];
    let mut map = http::HeaderMap::new();
    for (name, value) in headers {
        let name = http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| format!("header `{name}`: {e}"))?;
        if name.as_str().starts_with("mcp-") || name == http::header::AUTHORIZATION {
            return Err(format!("header `{name}` is the protocol's own"));
        }
        if BLOCKED.contains(&name.as_str()) {
            return Err(format!("header `{name}` is a hop-by-hop or framing header"));
        }
        let mut value =
            http::HeaderValue::from_str(value).map_err(|e| format!("header `{name}`: {e}"))?;
        value.set_sensitive(true);
        map.insert(name, value);
    }
    Ok(map)
}

/// A connection's caller's latest token, for exchange.
#[cfg(feature = "oauth")]
struct SlotSource(crate::link::Subject);

#[cfg(feature = "oauth")]
#[async_trait::async_trait]
impl turbomcp_transport_http::oauth::SubjectSource for SlotSource {
    async fn subject_token(&self) -> Option<zeroize::Zeroizing<String>> {
        self.0
            .lock()
            .as_ref()
            .map(|token| zeroize::Zeroizing::new(token.secret().to_owned()))
    }
}

/// The program `command` names, found as Windows' own shell finds it.
///
/// `std::process::Command` tries only `.exe` on Windows, and the commands
/// MCP configurations name most (`npx`, and other package runners) are
/// `.cmd` shims, which it reported as not found. Resolved here through
/// `PATHEXT`, in the `PATH` the child gets. A name with a directory in it,
/// or one not found, is left as it is, for spawning to fail on as before.
#[cfg(windows)]
fn windows_program(
    command: &str,
    env: &std::collections::BTreeMap<String, String>,
    inherit: Inherit,
    cwd: Option<&std::path::Path>,
) -> std::ffi::OsString {
    if command.contains(['/', '\\', ':']) {
        return command.into();
    }
    // Windows variable names ignore case (`Path` is common).
    let path = match env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
    {
        Some((_, value)) => Some(std::ffi::OsString::from(value)),
        None => match inherit {
            Inherit::Nothing => None,
            Inherit::All | Inherit::Safe => std::env::var_os("PATH"),
        },
    };
    let cwd = match cwd {
        Some(dir) => Ok(dir.to_path_buf()),
        None => std::env::current_dir(),
    };
    match (path, cwd) {
        (Some(path), Ok(cwd)) => which::which_in(command, Some(path), cwd)
            .map_or_else(|_| command.into(), std::path::PathBuf::into_os_string),
        _ => command.into(),
    }
}

/// Refuse credentials a stdio upstream has nowhere to put: it takes its
/// own from its environment, and a token configured for it would otherwise
/// be dropped without a word.
pub(crate) fn check_auth(upstream: &Upstream, auth: &OutboundAuth) -> Result<(), ProxyError> {
    if matches!(upstream, Upstream::Stdio { .. }) && !matches!(auth, OutboundAuth::None) {
        return Err(ProxyError::Config(
            "a stdio upstream gets credentials from its environment (`Upstream::with_env`), \
             not `OutboundAuth`"
                .into(),
        ));
    }
    #[cfg(all(feature = "websocket", feature = "oauth"))]
    if matches!(upstream, Upstream::WebSocket { .. })
        && matches!(
            auth,
            OutboundAuth::ClientCredentials(_) | OutboundAuth::TokenExchange(_)
        )
    {
        return Err(ProxyError::Config(
            "OAuth dynamic token grants are not supported on WebSocket upstreams; \
             use Streamable HTTP or a static bearer token"
                .into(),
        ));
    }
    Ok(())
}

/// Connect `client` to `upstream` the way a
/// [`RemoteServer`](crate::RemoteServer) does, for a client of your own: a
/// stdio upstream starts with only the environment its
/// [`Inherit`] policy passes on, in its own process group, with its stderr
/// logged; an HTTP or WebSocket upstream gets its headers marked sensitive
/// (and the protocol's own `Mcp-*` refused) and `auth`'s credential.
///
/// The [`ServerProcess`] is the stdio upstream's child: shut it down after
/// closing the client (dropping it kills the server at once).
///
/// # Errors
/// [`ProxyError`] when the configuration is invalid (credentials for a
/// stdio upstream, a malformed header), the command can't start, or the
/// connection or handshake fails.
pub async fn connect(
    upstream: &Upstream,
    client: ClientBuilder,
    auth: &OutboundAuth,
) -> Result<(Client, Option<ServerProcess>), ProxyError> {
    check_auth(upstream, auth)?;
    let options = ConnectOptions {
        grace: Duration::from_secs(2),
        #[cfg(feature = "http")]
        credential: Credential::of(upstream, auth, None)?,
        #[cfg(feature = "http")]
        network: None,
    };
    self::upstream(upstream, &options, client, None).await
}

/// [`connect`], enforcing an explicit [`NetworkPolicy`](turbomcp_auth::NetworkPolicy)
/// (SSRF and DNS-rebinding defenses) on HTTP and WebSocket upstreams.
///
/// # Errors
/// As [`connect`], plus network-policy rejections.
#[cfg(feature = "http")]
#[cfg_attr(docsrs, doc(cfg(feature = "http")))]
pub async fn connect_with_policy(
    upstream: &Upstream,
    client: ClientBuilder,
    auth: &OutboundAuth,
    network: turbomcp_auth::NetworkPolicy,
) -> Result<(Client, Option<ServerProcess>), ProxyError> {
    check_auth(upstream, auth)?;
    let options = ConnectOptions {
        grace: Duration::from_secs(2),
        credential: Credential::of(upstream, auth, Some(&network))?,
        network: Some(network),
    };
    self::upstream(upstream, &options, client, None).await
}

/// How a connection to an upstream is made, beside where it goes.
pub(crate) struct ConnectOptions {
    pub(crate) grace: Duration,
    /// The credential presented to an HTTP or WebSocket upstream.
    #[cfg(feature = "http")]
    pub(crate) credential: Credential,
    /// Where an HTTP or WebSocket upstream may be (`None`: anywhere).
    #[cfg(feature = "http")]
    pub(crate) network: Option<turbomcp_auth::NetworkPolicy>,
}

/// Connect `client` to `upstream`, as `options` say.
pub(crate) async fn upstream(
    upstream: &Upstream,
    options: &ConnectOptions,
    client: ClientBuilder,
    subject: Option<&crate::link::Subject>,
) -> Result<(Client, Option<ServerProcess>), ProxyError> {
    #[cfg(feature = "http")]
    let bearer = options.credential.for_link(subject);
    #[cfg(not(feature = "http"))]
    let _ = subject;
    let grace = options.grace;
    let label = upstream.label();
    let connect_error = |source| ProxyError::Connect {
        upstream: label.clone(),
        source: Box::new(source),
    };
    match upstream {
        Upstream::Stdio {
            command,
            args,
            env,
            inherit,
            cwd,
        } => {
            // A child's credentials are its environment, which the operator
            // configured; there is no request to put a bearer on.
            #[cfg(windows)]
            let mut cmd = tokio::process::Command::new(windows_program(
                command,
                env,
                *inherit,
                cwd.as_deref(),
            ));
            #[cfg(not(windows))]
            let mut cmd = tokio::process::Command::new(command);
            match inherit {
                Inherit::All => {}
                Inherit::Nothing => {
                    cmd.env_clear();
                }
                Inherit::Safe => {
                    cmd.env_clear();
                    for name in Inherit::SAFE {
                        // An exported bash function (`() { …`) is code, not
                        // configuration.
                        if let Some(value) = std::env::var_os(name)
                            && !value.to_string_lossy().starts_with("()")
                        {
                            cmd.env(name, value);
                        }
                    }
                }
            }
            cmd.args(args)
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            // Its own process group, so shutdown reaches whatever it starts.
            #[cfg(unix)]
            cmd.process_group(0);
            let mut child = cmd.spawn().map_err(|source| ProxyError::Spawn {
                command: command.clone(),
                source,
            })?;
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                return Err(ProxyError::Spawn {
                    command: command.clone(),
                    source: std::io::Error::other("stdio pipes were not captured"),
                });
            };
            let process = ServerProcess::new(child)
                .with_grace(grace)
                .with_stderr_log(label.clone());
            let transport = LineTransport::new(BufReader::new(stdout), stdin, DefaultCodec);
            // On failure `process` drops, which kills the group.
            let client = client.connect(transport).await.map_err(connect_error)?;
            Ok((client, Some(process)))
        }
        #[cfg(feature = "http")]
        Upstream::Http { url, headers } => {
            let config = |e: &dyn std::fmt::Display| ProxyError::Config(format!("{label}: {e}"));
            let mut transport = turbomcp_transport_http::HttpClientTransport::new(url.clone())
                .map_err(|e| config(&e))?;
            let headers = header_map(headers).map_err(|e| config(&e))?;
            if let Some(policy) = &options.network {
                policy.validate_url(url).map_err(|e| config(&e))?;
                let http = policy
                    .client_builder()
                    .default_headers(headers)
                    .build()
                    .map_err(|e| config(&e))?;
                transport = transport.with_client(http);
            } else if !headers.is_empty() {
                transport = transport.with_headers(headers).map_err(|e| config(&e))?;
            }
            if let Some(bearer) = &bearer {
                transport = transport.with_bearer_source(Arc::clone(bearer));
            }
            let client = client.connect(transport).await.map_err(connect_error)?;
            Ok((client, None))
        }
        #[cfg(feature = "websocket")]
        Upstream::WebSocket { url, headers } => {
            use turbomcp_transport_http::WebSocketClientTransport;
            let mut request = http::Request::builder().uri(url.as_str());
            if let Some(map) = request.headers_mut() {
                map.extend(
                    header_map(headers).map_err(|e| ProxyError::Config(format!("{label}: {e}")))?,
                );
                // One token per upgrade: a connection outliving it is closed by
                // the server, and the next one gets a fresh token. Marked
                // sensitive and replaces any static `Authorization` header.
                if let Some(bearer) = &bearer
                    && let Some(token) = bearer.bearer().await
                {
                    let mut value =
                        http::HeaderValue::from_str(&format!("Bearer {}", token.as_str()))
                            .map_err(|e| ProxyError::Config(format!("{label}: {e}")))?;
                    value.set_sensitive(true);
                    map.insert(http::header::AUTHORIZATION, value);
                }
            }
            let request = request
                .body(())
                .map_err(|e| ProxyError::Config(format!("{label}: {e}")))?;
            let unreachable = |e: &dyn std::fmt::Display| ProxyError::Dial {
                upstream: label.clone(),
                source: std::io::Error::other(e.to_string()),
            };
            let transport =
                match &options.network {
                    None => WebSocketClientTransport::connect(request)
                        .await
                        .map_err(|e| unreachable(&e))?,
                    Some(policy) => {
                        // Checked as its HTTP equivalent, then connected to an
                        // address the policy resolved, so it can't be rebound.
                        let parsed: http::Uri = url
                            .parse()
                            .map_err(|e| ProxyError::Config(format!("{label}: {e}")))?;
                        let as_http = crate::upstream::ws_to_http_url(url);
                        policy
                            .validate_url(&as_http)
                            .map_err(|e| ProxyError::Config(format!("{label}: {e}")))?;
                        let host = parsed
                            .host()
                            .ok_or_else(|| ProxyError::Config(format!("{label}: no host")))?;
                        let port = parsed.port_u16().unwrap_or(
                            if parsed
                                .scheme_str()
                                .is_some_and(|s| s.eq_ignore_ascii_case("wss"))
                            {
                                443
                            } else {
                                80
                            },
                        );
                        let addresses = policy.resolve(host, port).await.map_err(|source| {
                            ProxyError::Dial {
                                upstream: label.clone(),
                                source,
                            }
                        })?;
                        let stream = tokio::time::timeout(
                            Duration::from_secs(30),
                            tokio::net::TcpStream::connect(addresses.as_slice()),
                        )
                        .await
                        .map_err(|_| ProxyError::Dial {
                            upstream: label.clone(),
                            source: std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "TCP connect timed out",
                            ),
                        })?
                        .map_err(|source| ProxyError::Dial {
                            upstream: label.clone(),
                            source,
                        })?;
                        WebSocketClientTransport::connect_over(request, stream)
                            .await
                            .map_err(|e| unreachable(&e))?
                    }
                };
            let client = client.connect(transport).await.map_err(connect_error)?;
            Ok((client, None))
        }
    }
}
