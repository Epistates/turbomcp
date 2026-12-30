//! `turbomcp proxy`: the servers in an mcpServers configuration, served as
//! one, over stdio (one entry in a host's own configuration standing for
//! all of them) or Streamable HTTP.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Args;
use turbomcp::proxy::{OutboundAuth, ProxyError, RemoteServer};
use turbomcp::{CancellationToken, Composite, Implementation, McpServerCore};

use crate::Failure;
use crate::config::Server;

/// Arguments of `turbomcp proxy`.
#[derive(Args, Debug)]
pub struct ProxyArgs {
    /// The mcpServers configuration listing the servers to serve.
    #[arg(long, value_name = "FILE", env = "TURBOMCP_CONFIG")]
    pub config: PathBuf,

    /// Serve Streamable HTTP on this address instead of stdio. Port 0
    /// takes any free port; the log names the one it got.
    #[arg(long, value_name = "ADDR")]
    pub http: Option<SocketAddr>,

    /// The MCP endpoint's path, with `--http`.
    #[arg(long, value_name = "PATH", default_value = "/mcp", requires = "http")]
    pub path: String,

    /// Serve only these servers (comma-separated names).
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub only: Vec<String>,

    /// What joins a server's name to its tools' and prompts' names.
    #[arg(long, default_value = "__")]
    pub separator: String,

    /// Fail if any server can't be used (an entry this command can't read,
    /// or a server that can't be reached), instead of serving the others.
    #[arg(long)]
    pub strict: bool,

    /// Seconds to keep trying a server that can't be reached at startup
    /// (one still starting, or fetching itself on first run) before
    /// serving without it; 0 tries once.
    #[arg(long, value_name = "SECONDS", default_value_t = 30)]
    pub retry_for: u64,

    /// Seconds an upstream may go silent on a call before it fails (default
    /// 60). Each progress report it sends restarts the clock, so a long
    /// operation that keeps reporting runs on, for up to an hour.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: Option<u64>,

    /// Require OAuth 2.1 bearer tokens on `--http`: JWTs issued by this
    /// authorization server (its issuer identifier).
    #[arg(long, value_name = "URL", requires_all = ["http", "auth_jwks"])]
    pub auth_issuer: Option<String>,

    /// Where the issuer publishes its signing keys (its `jwks_uri`).
    #[arg(long, value_name = "URL", requires = "auth_issuer")]
    pub auth_jwks: Option<String>,

    /// The gateway's resource identifier, which tokens must name in `aud`
    /// (default: the endpoint's URL on the bound address).
    #[arg(long, value_name = "URL", requires = "auth_issuer")]
    pub auth_audience: Option<String>,

    /// Scopes every request's token must carry (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "SCOPES",
        requires = "auth_issuer"
    )]
    pub auth_scopes: Vec<String>,

    /// Serve `--http` beyond loopback with no authentication (or fetch the
    /// issuer's keys over plain HTTP). Without it either is refused:
    /// anyone who can reach the gateway can use every server behind it,
    /// commands included.
    #[arg(long, requires = "http")]
    pub insecure: bool,

    /// A browser origin allowed to call `--http` (repeatable; by default
    /// only requests without an `Origin`, and loopback origins on a
    /// loopback address, are).
    #[arg(long = "allow-origin", value_name = "ORIGIN", requires = "http")]
    pub allow_origins: Vec<String>,

    /// A `Host` the `--http` endpoint answers to beyond the bound address
    /// (repeatable): the name clients reach it by behind a proxy.
    #[arg(long = "allow-host", value_name = "HOST", requires = "http")]
    pub allow_hosts: Vec<String>,

    /// Upstream connections the gateway keeps open per server; past it a call
    /// is refused, not someone else's connection closed.
    #[arg(long, value_name = "N", default_value_t = 1000)]
    pub max_connections: u64,

    /// Upstream connections one caller may hold per server (one per
    /// session, for a server keyed by session).
    #[arg(long, value_name = "N", default_value_t = 32)]
    pub max_connections_per_caller: u64,

    /// Seconds an unused upstream connection kept for one authenticated
    /// caller, or one session, stays open (0: until shutdown). The
    /// connection every caller shares, which is the only one over stdio,
    /// and one holding a resource subscription stay open.
    #[arg(long, value_name = "SECONDS", default_value_t = 600)]
    pub idle_timeout: u64,

    /// Seconds in-flight `--http` requests get to finish on shutdown.
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    pub drain: u64,
}

/// Fan-out [`turbomcp::SessionObserver`] so every mounted [`RemoteServer`]
/// releases its `UpstreamKey::Session` connection when a downstream session ends.
struct ProxySessionObserver(Vec<RemoteServer>);

impl turbomcp::SessionObserver for ProxySessionObserver {
    fn session_ended(&self, session: &turbomcp::EndedSession<'_>) {
        for remote in &self.0 {
            remote.session_ended(session);
        }
    }
}

/// Refuse an `--http` front door the command line can't serve: an invalid
/// `--path`, an open gateway beyond loopback, an `--auth-jwks` over plain
/// HTTP, a relative `--auth-audience`, or every address with no
/// `--auth-audience`. Checked before anything is bound, so a port the system
/// refuses doesn't hide a mistake in the command.
fn front_door(args: &ProxyArgs, requested: SocketAddr) -> Result<()> {
    if !args.path.starts_with('/') {
        bail!("--path `{}` must start with `/`", args.path);
    }
    // As `HttpConfig::with_path` requires: the router would panic on a
    // segment starting with `:` or `*`, and take `{…}` for a capture.
    if args.path.contains(['{', '}'])
        || args
            .path
            .split('/')
            .any(|segment| segment.starts_with([':', '*']))
    {
        bail!(
            "--path `{}` must be a literal path, with no `{{…}}` capture and no segment \
             starting with `:` or `*`",
            args.path
        );
    }
    let (Some(_), Some(jwks)) = (&args.auth_issuer, &args.auth_jwks) else {
        if !requested.ip().is_loopback() && !args.insecure {
            bail!(
                "serving {requested} beyond loopback with no authentication would let anyone \
                 who can reach it use every server behind it: authenticate callers with \
                 --auth-issuer, or pass --insecure"
            );
        }
        return Ok(());
    };
    // Use the same parser as the HTTP client and keep the URL out of errors.
    let jwks_uri =
        turbomcp_auth::reqwest::Url::parse(jwks).context("--auth-jwks is not a valid URL")?;
    if !jwks_uri.username().is_empty()
        || jwks_uri.password().is_some()
        || jwks_uri.fragment().is_some()
    {
        bail!("--auth-jwks must not contain credentials or a fragment");
    }
    match jwks_uri.scheme() {
        "https" => {}
        "http" if args.insecure || is_loopback_url(&jwks_uri) => {}
        "http" => bail!(
            "--auth-jwks is plain HTTP: whoever is on the path could hand the gateway \
             their own keys (use https, or --insecure)"
        ),
        _ => {
            bail!("--auth-jwks must be an https:// URL (or http:// on loopback / with --insecure)")
        }
    }
    if let Some(audience) = &args.auth_audience {
        let parsed: http::Uri = audience
            .parse()
            .with_context(|| format!("--auth-audience `{audience}` is not a valid URL"))?;
        if parsed.scheme_str().is_none() || parsed.authority().is_none() {
            bail!("--auth-audience `{audience}` must be an absolute URL with scheme and host");
        }
    } else if requested.ip().is_unspecified() {
        bail!(
            "bound to every address, the gateway can't tell which URL clients reach it by: \
             give it with --auth-audience"
        );
    }
    Ok(())
}

/// The front door for `--http`, once [`front_door`] passed: bearer tokens
/// checked against the issuer's keys, `aud`, `iss` and `exp`, with the
/// RFC 9728 metadata a client needs to find the issuer, at `addr`.
fn authenticator(
    args: &ProxyArgs,
    addr: SocketAddr,
    retain_tokens: bool,
) -> Result<Option<std::sync::Arc<dyn turbomcp::HttpAuthenticator>>> {
    let (Some(issuer), Some(jwks)) = (&args.auth_issuer, &args.auth_jwks) else {
        return Ok(None);
    };
    let resource = args
        .auth_audience
        .clone()
        .unwrap_or_else(|| format!("http://{addr}{}", args.path));
    let parsed: http::Uri = resource
        .parse()
        .with_context(|| format!("--auth-audience `{resource}` is not a URL"))?;
    let origin = format!(
        "{}://{}",
        parsed.scheme_str().unwrap_or("http"),
        parsed
            .authority()
            .map(http::uri::Authority::as_str)
            .unwrap_or_default()
    );
    // RFC 9728 §3.1: the well-known name goes between the origin and the path.
    let metadata_url = format!(
        "{origin}/.well-known/oauth-protected-resource{}",
        parsed.path().trim_end_matches('/')
    );
    let keys = turbomcp_auth::HttpJwks::new(jwks.clone(), std::time::Duration::from_secs(3600));
    let validator = turbomcp_auth::JwtValidator::new(keys, resource.clone(), issuer.clone());
    let mut server = turbomcp_auth::ResourceServer::new(
        validator,
        turbomcp_auth::ResourceMetadata::new(resource, [issuer.clone()]),
        metadata_url,
    );
    if !args.auth_scopes.is_empty() {
        server = server.with_required_scopes(args.auth_scopes.clone());
    }
    // Token exchange needs the caller's token after authentication.
    server = server.with_token_retention(retain_tokens);
    Ok(Some(std::sync::Arc::new(server)))
}

/// Whether `url`'s host is a loopback address or `localhost`.
fn is_loopback_url(url: &turbomcp_auth::reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// A server's name, and how connecting to it went.
type Connected = (String, Result<RemoteServer, ProxyError>);

/// Connect to `server`, retrying for `retry_for` while it can't be reached
/// (a server still starting, an `npx` package still downloading). A command
/// that can't start, or a configuration the library refuses, isn't retried.
async fn connect(server: Server, args: &ProxyArgs, retry_for: Duration) -> Connected {
    let deadline = tokio::time::Instant::now() + retry_for;
    let mut backoff = Duration::from_millis(500);
    loop {
        let settings = &server.settings;
        let mut remote = RemoteServer::builder(server.upstream.clone())
            .with_auth(settings.auth.clone())
            .with_forward_sampling(settings.forward_sampling)
            .with_forward_roots(settings.forward_roots)
            .with_tags(settings.tags.clone())
            .with_max_connections(args.max_connections)
            .with_max_connections_per_caller(args.max_connections_per_caller)
            .with_idle_timeout(Duration::from_secs(args.idle_timeout));
        if let Some(timeout) = settings.timeout.or(args.timeout.map(Duration::from_secs)) {
            remote = remote.with_timeout(timeout);
        }
        if let Some(key) = settings.key {
            remote = remote.with_key(key);
        }
        let outcome = if retry_for.is_zero() {
            remote.connect().await
        } else {
            match tokio::time::timeout_at(deadline, remote.connect()).await {
                Ok(res) => res,
                Err(_) => {
                    let upstream = server.name.clone();
                    return (
                        server.name,
                        Err(ProxyError::Dial {
                            upstream,
                            source: std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                format!("timed out connecting after {retry_for:?}"),
                            ),
                        }),
                    );
                }
            }
        };
        let outcome = outcome.map_err(refused_credentials);
        let retryable = matches!(
            outcome,
            Err(ProxyError::Connect { .. } | ProxyError::Dial { .. })
        );
        if !retryable || tokio::time::Instant::now() + backoff > deadline {
            return (server.name, outcome);
        }
        if let Err(ref err) = outcome {
            tracing::info!(
                server = %server.name,
                error = %err,
                "not reachable yet; retrying"
            );
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// An upstream that answered the handshake `401` or `403` needs
/// credentials, which waiting won't bring: a configuration error, reported
/// as one, where it was retried for `--retry-for` and then called
/// unreachable.
fn refused_credentials(error: ProxyError) -> ProxyError {
    if let ProxyError::Connect { upstream, source } = &error
        && let turbomcp::client::ClientError::Http(failure) = source.as_ref()
        && matches!(failure.status, 401 | 403)
    {
        return ProxyError::Config(format!(
            "{upstream} refused the gateway (HTTP {}): it needs credentials; set \
             `turbomcp.auth` or an `Authorization` header in its entry",
            failure.status
        ));
    }
    error
}

/// Resolves on `SIGINT` (Ctrl-C) or, on Unix, `SIGTERM` (what `docker stop`
/// and systemd send).
///
/// The Unix handlers are installed when this is called, not when the future
/// is first polled: called first thing, a signal that lands after the
/// listener is bound but before serving is polled is a shutdown, where it
/// used to take the default action and kill the process without draining.
pub(crate) fn terminated() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let term = signal(SignalKind::terminate());
        let int = signal(SignalKind::interrupt());
        async move {
            match (term, int) {
                (Ok(mut term), Ok(mut int)) => {
                    tokio::select! {
                        _ = term.recv() => {}
                        _ = int.recv() => {}
                    }
                }
                (term, int) => {
                    if let Some(e) = term.as_ref().err().or(int.as_ref().err()) {
                        tracing::warn!(error = %e, "a shutdown signal can't be handled");
                    }
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
    }
    #[cfg(not(unix))]
    async {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run(args: ProxyArgs) -> Result<()> {
    // Before anything binds or spawns: see `terminated`.
    let terminated = terminated();
    tokio::pin!(terminated);
    let loaded = crate::config::load(&args.config, &args.only).context(Failure::Usage)?;
    for (name, reason) in &loaded.skipped {
        if args.strict {
            return Err(anyhow::anyhow!("server `{name}`: {reason:#}").context(Failure::Usage));
        }
        tracing::warn!(server = %name, reason = format!("{reason:#}"), "skipped");
    }
    let servers = loaded.servers;
    if servers.is_empty() {
        return Err(
            anyhow::anyhow!("no usable servers in {}", args.config.display())
                .context(Failure::Usage),
        );
    }
    let exchanging = servers
        .iter()
        .any(|s| matches!(s.settings.auth, OutboundAuth::TokenExchange(_)));
    if exchanging && args.auth_issuer.is_none() {
        return Err(anyhow::anyhow!(
            "a server uses `tokenExchange`, which exchanges each caller's token: \
             authenticate callers with --auth-issuer"
        )
        .context(Failure::Usage));
    }
    let front = match args.http {
        Some(requested) => {
            front_door(&args, requested).context(Failure::Usage)?;
            // Bound before anything that names the address is built, so a
            // port of 0 takes whichever is free and the resource URL the
            // gateway advertises names the port it got.
            let listener = tokio::net::TcpListener::bind(requested)
                .await
                .with_context(|| format!("binding {requested}"))
                .context(Failure::Connect)?;
            let addr = listener.local_addr().context("reading the bound address")?;
            let authenticator = authenticator(&args, addr, exchanging).context(Failure::Usage)?;
            Some((listener, addr, authenticator))
        }
        None => None,
    };

    // Every upstream at once: a slow one doesn't hold up the rest. Race
    // startup against SIGINT/SIGTERM so Ctrl-C exits immediately instead of
    // waiting out the retry window.
    let retry_for = Duration::from_secs(args.retry_for);
    let mut connecting: futures::stream::FuturesUnordered<_> = servers
        .into_iter()
        .enumerate()
        .map(|(at, server)| {
            let args = &args;
            async move { (at, connect(server, args, retry_for).await) }
        })
        .collect();
    let mut results: Vec<(usize, Connected)> = Vec::new();
    loop {
        tokio::select! {
            biased;
            () = &mut terminated => {
                tracing::info!("shutdown signal received during startup");
                // What has connected is shut down cleanly; what's still
                // connecting is dropped.
                drop(connecting);
                let connected = results.iter().filter_map(|(_, (_, r))| r.as_ref().ok());
                futures::future::join_all(connected.map(RemoteServer::shutdown)).await;
                return Ok(());
            }
            next = futures::StreamExt::next(&mut connecting) => match next {
                Some(result) => results.push(result),
                None => break,
            },
        }
    }
    // In the configuration's order, as they're mounted.
    results.sort_by_key(|(at, _)| *at);
    let mut remotes = Vec::new();
    let mut failed = None;
    for (_, (name, connected)) in results {
        match connected {
            Ok(remote) => remotes.push((name, remote)),
            // A configuration error won't clear on a restart, so it isn't
            // reported as a server that couldn't be reached.
            Err(e @ ProxyError::Config(_)) if !args.strict => {
                tracing::warn!(
                    server = %name,
                    error = format!("{:#}", anyhow::Error::new(e)),
                    "misconfigured; serving the others (fix its entry and restart)"
                );
            }
            Err(e) if !args.strict => {
                tracing::warn!(
                    server = %name,
                    error = format!("{:#}", anyhow::Error::new(e)),
                    "unreachable; serving the others (restart to try it again)"
                );
            }
            Err(e) => {
                failed.get_or_insert((name, e));
            }
        }
    }
    // Under `--strict`, one server that couldn't be reached ends startup, and
    // every one that did connect, whatever its place, is shut down cleanly.
    if let Some((name, e)) = failed {
        futures::future::join_all(remotes.iter().map(|(_, remote)| remote.shutdown())).await;
        return Err(anyhow::Error::new(e)
            .context(Failure::Connect)
            .context(format!("server `{name}`")));
    }
    if remotes.is_empty() {
        return Err(anyhow::anyhow!("no server could be reached").context(Failure::Connect));
    }

    let mut gateway = match Composite::new(Implementation::new(
        "turbomcp-proxy",
        env!("CARGO_PKG_VERSION"),
    ))
    .with_separator(args.separator.clone())
    {
        Ok(g) => g,
        Err(e) => {
            futures::future::join_all(remotes.iter().map(|(_, remote)| remote.shutdown())).await;
            return Err(anyhow::Error::new(e).context(Failure::Usage));
        }
    };
    let instructions: Vec<String> = remotes
        .iter()
        .filter_map(|(name, remote)| {
            remote
                .instructions()
                .map(|text| format!("{name}{}: {text}", args.separator))
        })
        .collect();
    if !instructions.is_empty() {
        gateway = gateway.with_instructions(instructions.join("\n\n"));
    }
    for (name, remote) in &remotes {
        match gateway
            .mount(name, remote.clone().into_server())
            .with_context(|| format!("server `{name}`"))
        {
            Ok(g) => gateway = g,
            Err(e) => {
                futures::future::join_all(remotes.iter().map(|(_, remote)| remote.shutdown()))
                    .await;
                return Err(e.context(Failure::Usage));
            }
        }
    }
    let observer = std::sync::Arc::new(ProxySessionObserver(
        remotes.iter().map(|(_, r)| r.clone()).collect(),
    ));
    let server = turbomcp::Server::new(
        gateway
            .into_server()
            .with_session_observer(observer)
            .build(),
    );
    for (_, remote) in &remotes {
        remote.forward_changes_to(server.notifier());
    }
    let names: Vec<&str> = remotes.iter().map(|(name, _)| name.as_str()).collect();
    tracing::info!(servers = ?names, "serving");

    let shutdown = CancellationToken::new();
    let drains = front.is_some();
    let serving = async {
        match front {
            Some((listener, addr, authenticator)) => {
                if authenticator.is_none() && !addr.ip().is_loopback() {
                    tracing::warn!(%addr, "serving beyond loopback with no authentication (--insecure)");
                }
                let mut config = turbomcp::http::HttpConfig::new()
                    .with_path(args.path.clone())
                    .with_shutdown(shutdown.clone());
                if let Some(authenticator) = authenticator {
                    config = config.with_authenticator(authenticator);
                }
                for origin in &args.allow_origins {
                    config = config.with_allowed_origin(origin.clone());
                }
                for host in &args.allow_hosts {
                    config = config.with_allowed_host(host.clone());
                }
                server
                    .serve(turbomcp::http::Http::listener(listener).with_config(config))
                    .await
                    .context("serving")
            }
            None => server.serve(turbomcp::stdio()).await.context("serving"),
        }
    };
    tokio::pin!(serving);
    let result = tokio::select! {
        result = &mut serving => result,
        () = &mut terminated => {
            // In-flight requests get to finish, within the drain window.
            // Over stdio there is nothing to drain.
            shutdown.cancel();
            let drain = Duration::from_secs(if drains { args.drain } else { 0 });
            match tokio::time::timeout(drain, &mut serving).await {
                Ok(result) => result,
                Err(_) => {
                    if drains {
                        tracing::warn!("requests still running after the drain window; stopping");
                    }
                    Ok(())
                }
            }
        }
    };
    // Each stdio upstream gets the spec's shutdown, whatever ended serving.
    futures::future::join_all(remotes.iter().map(|(_, remote)| remote.shutdown())).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        args: ProxyArgs,
    }

    fn parse(extra: &[&str]) -> ProxyArgs {
        let mut argv = vec!["turbomcp", "--config", "c.json", "--http", "127.0.0.1:0"];
        argv.extend_from_slice(extra);
        Line::try_parse_from(argv).unwrap().args
    }

    #[test]
    fn front_door_validates_jwks_scheme() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let with_jwks = |url: &str, insecure: bool| {
            let mut extra = vec![
                "--auth-issuer",
                "https://issuer.example",
                "--auth-jwks",
                url,
            ];
            if insecure {
                extra.push("--insecure");
            }
            parse(&extra)
        };
        assert!(front_door(&with_jwks("https://issuer.example/jwks", false), addr).is_ok());
        assert!(front_door(&with_jwks("http://127.0.0.1:8080/jwks", false), addr).is_ok());
        assert!(front_door(&with_jwks("http://issuer.example/jwks", false), addr).is_err());
        assert!(front_door(&with_jwks("http://issuer.example/jwks", true), addr).is_ok());
        for bad in [
            "https://user:secret@issuer.example/keys",
            "https://issuer.example/keys#secret",
            "http://issuer.example/keys?token=secret",
            "invalid secret",
        ] {
            let error = front_door(&with_jwks(bad, false), addr).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"));
        }
        assert!(front_door(&with_jwks("file:///etc/passwd", true), addr).is_err());
        assert!(front_door(&with_jwks("ftp://issuer.example/jwks", false), addr).is_err());
    }
}
