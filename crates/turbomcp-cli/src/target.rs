//! What an operation connects to: an endpoint URL, a command to launch over
//! stdio, or a server named in a configuration file.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};
use turbomcp::client::{Client, ClientBuilder, ConnectMode};
use turbomcp::proxy::{Inherit, OutboundAuth, Upstream};

/// Where to connect, and how.
#[derive(Args, Debug, Clone)]
pub struct Target {
    /// Use the server named NAME in the configuration file (`--config`).
    #[arg(long, value_name = "NAME", requires = "config")]
    pub server: Option<String>,

    /// An mcpServers configuration file, for `--server`.
    #[arg(long, value_name = "FILE", env = "TURBOMCP_CONFIG")]
    pub config: Option<PathBuf>,

    /// How to connect: `auto`, `stateless` or `stateful`.
    #[arg(long, value_enum, default_value_t = Mode::Auto)]
    pub mode: Mode,

    /// A bearer token for an HTTP or WebSocket server. Without any
    /// `--bearer` option, a server given by URL gets `TURBOMCP_BEARER` from
    /// the environment; a command or a configured server never does.
    #[arg(long, conflicts_with_all = ["bearer_stdin", "bearer_file"])]
    pub bearer: Option<String>,

    /// Read the bearer token from stdin (trimmed of trailing newline).
    #[arg(long, conflicts_with_all = ["bearer", "bearer_file"])]
    pub bearer_stdin: bool,

    /// Read the bearer token from a file (trimmed of trailing whitespace).
    #[arg(long, value_name = "FILE", conflicts_with_all = ["bearer", "bearer_stdin"])]
    pub bearer_file: Option<PathBuf>,

    /// Outbound network policy for HTTP/WebSocket targets: `default` or `public-only`.
    #[arg(long, value_enum)]
    pub network_policy: Option<TargetNetworkPolicy>,

    /// A header for an HTTP or WebSocket server, as `Name: value`
    /// (repeatable).
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub headers: Vec<String>,

    /// What a command server inherits of this environment: the variables
    /// a program needs to run (`safe`, the default, as MCP hosts do), all of
    /// it, or nothing. Pass more with `--env`.
    #[arg(long, value_enum, default_value_t = InheritEnv::Safe)]
    pub inherit_env: InheritEnv,

    /// Set a variable in a command server's environment: `KEY=VALUE`, or
    /// `KEY` to pass this environment's value (repeatable).
    #[arg(short = 'e', long = "env", value_name = "KEY[=VALUE]")]
    pub env: Vec<String>,

    /// Give up on a request after this many seconds.
    #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: u64,

    /// The server: an `http(s)://` or `ws(s)://` URL, or a command and its
    /// arguments (put options before it).
    ///
    /// Everything from the server on is its own, flags included, but an
    /// option before it must be one of this command's: one it doesn't know
    /// is refused by name, where it used to be taken for the command to run.
    #[arg(trailing_var_arg = true, value_name = "SERVER")]
    pub words: Vec<String>,
}

/// Outbound network policy for HTTP/WebSocket targets.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetNetworkPolicy {
    /// Allow private/loopback endpoints (operator-configured targets).
    Default,
    /// Restrict to public HTTPS/WSS addresses (SSRF defense).
    PublicOnly,
}

/// How to connect: which protocol model to speak.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Stateless where the server serves it, else the stateful handshake.
    Auto,
    /// The stateless model only (`2026-07-28`).
    Stateless,
    /// The stateful `initialize` handshake (`2025-11-25`, or `2025-06-18`).
    Stateful,
}

impl From<Mode> for ConnectMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Auto => Self::Auto,
            Mode::Stateless => Self::Stateless,
            Mode::Stateful => Self::Stateful,
        }
    }
}

/// What a command server inherits.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum InheritEnv {
    /// `HOME`, `PATH`, `USER` and the like.
    Safe,
    /// Everything.
    All,
    /// Nothing.
    None,
}

impl From<InheritEnv> for Inherit {
    fn from(what: InheritEnv) -> Self {
        match what {
            InheritEnv::Safe => Self::Safe,
            InheritEnv::All => Self::All,
            InheritEnv::None => Self::Nothing,
        }
    }
}

/// A live connection, and the child process behind it when there is one.
pub struct Connected {
    pub client: Client,
    child: Option<turbomcp::client::ServerProcess>,
}

impl Connected {
    /// End the connection (and the child: closing its stdin is the spec's
    /// shutdown, then `SIGTERM` and `SIGKILL` for a server that ignores it).
    pub async fn close(self) {
        self.client.close().await;
        if let Some(child) = self.child {
            child.with_grace(Duration::from_secs(2)).shutdown().await;
        }
    }
}

/// Case-insensitive `http://` or `https://` scheme prefix check.
fn is_http_url(s: &str) -> bool {
    s.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || s.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

/// Case-insensitive `ws://` or `wss://` scheme prefix check.
fn is_ws_url(s: &str) -> bool {
    s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
        || s.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("wss://"))
}

/// The environment variable a server given by URL takes its bearer token
/// from when no `--bearer` option gives one.
const BEARER_ENV: &str = "TURBOMCP_BEARER";

impl Target {
    /// The upstream this target names, and what to authenticate there with.
    /// Reads `--bearer-stdin` or `--bearer-file`, so call it once per
    /// command and pass the result to [`connect_as`](Self::connect_as).
    pub fn upstream(&self) -> Result<(Upstream, OutboundAuth)> {
        self.upstream_with(std::env::var(BEARER_ENV).ok(), |key| std::env::var_os(key))
    }

    /// [`upstream`](Self::upstream), with `TURBOMCP_BEARER`'s value given,
    /// and `lookup` reading this environment for `--env KEY`.
    fn upstream_with(
        &self,
        env_bearer: Option<String>,
        lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<(Upstream, OutboundAuth)> {
        let by_url = self.server.is_none()
            && self
                .words
                .first()
                .is_some_and(|word| is_http_url(word) || is_ws_url(word));
        let (mut upstream, mut auth) = match (&self.server, self.words.as_slice()) {
            (Some(_), [_, ..]) => bail!("give either `--server` or a SERVER, not both"),
            (None, []) => bail!("no server: give a URL, a command, or `--config` and `--server`"),
            (Some(name), []) => {
                let path = self
                    .config
                    .as_ref()
                    .context("`--server` needs `--config`")?;
                let server = crate::config::load(path, std::slice::from_ref(name))?
                    .servers
                    .pop()
                    .with_context(|| format!("no enabled server `{name}` in {}", path.display()))?;
                (server.upstream, server.settings.auth)
            }
            (None, [url]) if is_http_url(url) => (Upstream::http(url.clone()), OutboundAuth::None),
            (None, [url]) if is_ws_url(url) => {
                (Upstream::websocket(url.clone()), OutboundAuth::None)
            }
            // Neither the words nor the URL go into the message: what follows a
            // URL is most often `--bearer TOKEN`, and a URL can carry a key in
            // its query, and stderr ends up in CI logs.
            (None, [url, extra @ ..])
                if !extra.is_empty() && (is_http_url(url) || is_ws_url(url)) =>
            {
                bail!(
                    "{} unexpected argument(s) after the server URL; put CLI options such as \
                     `--bearer` or `--header` before the URL",
                    extra.len()
                );
            }
            (None, [command, args @ ..]) => (
                Upstream::stdio(command.clone(), args.iter().cloned())
                    .with_inherited_env(self.inherit_env.into()),
                OutboundAuth::None,
            ),
        };
        let stdio = matches!(upstream, Upstream::Stdio { .. });
        let has_bearer = self.bearer.is_some() || self.bearer_stdin || self.bearer_file.is_some();
        if stdio && (has_bearer || !self.headers.is_empty()) {
            bail!(
                "`--bearer`, `--bearer-stdin`, `--bearer-file`, and `--header` are for HTTP \
                 and WebSocket servers; a command gets credentials from its environment: pass \
                 them with `--env`"
            );
        }
        if !stdio && !self.env.is_empty() {
            bail!("`--env` is for a command server; an HTTP or WebSocket server has its own");
        }
        for var in &self.env {
            let (key, value) = match var.split_once('=') {
                Some((key, value)) => (key, value.to_owned()),
                None => {
                    let value = lookup(var)
                        .with_context(|| format!("`--env {var}`: `{var}` is not set here"))?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("`--env {var}`: its value isn't UTF-8"))?;
                    (var.as_str(), value)
                }
            };
            if key.is_empty() {
                bail!("invalid `--env`: expected `KEY=VALUE` or `KEY`");
            }
            upstream = upstream.with_env(key, value);
        }
        for header in &self.headers {
            let (name, value) = header
                .split_once(':')
                .with_context(|| "invalid `--header`: expected `Name: value`")?;
            let name = name.trim();
            if name.eq_ignore_ascii_case("authorization") {
                bail!(
                    "give the token with `--bearer`, `--bearer-stdin` or `--bearer-file`, \
                     not as an `Authorization` header"
                );
            }
            upstream = upstream.with_header(name, value.trim());
        }
        if let Some(token) = &self.bearer {
            auth = OutboundAuth::bearer(token.clone());
        } else if self.bearer_stdin {
            const MAX_BEARER_BYTES: u64 = 16 * 1024;
            use std::io::Read as _;
            let mut buf = String::new();
            std::io::stdin()
                .take(MAX_BEARER_BYTES + 1)
                .read_to_string(&mut buf)
                .context("reading bearer token from stdin")?;
            if buf.len() as u64 > MAX_BEARER_BYTES {
                bail!("`--bearer-stdin` exceeds the {MAX_BEARER_BYTES} byte limit");
            }
            let token = buf.trim().to_owned();
            if token.is_empty() {
                bail!("`--bearer-stdin` received an empty token");
            }
            auth = OutboundAuth::bearer(token);
        } else if let Some(path) = &self.bearer_file {
            const MAX_BEARER_BYTES: u64 = 16 * 1024;
            use std::io::Read as _;
            let file = std::fs::File::open(path)
                .with_context(|| format!("reading bearer token from {}", path.display()))?;
            let mut text = String::new();
            file.take(MAX_BEARER_BYTES + 1)
                .read_to_string(&mut text)
                .with_context(|| format!("reading bearer token from {}", path.display()))?;
            if text.len() as u64 > MAX_BEARER_BYTES {
                bail!(
                    "`--bearer-file` {} exceeds the {MAX_BEARER_BYTES} byte limit",
                    path.display()
                );
            }
            let token = text.trim().to_owned();
            if token.is_empty() {
                bail!("`--bearer-file` {} is empty", path.display());
            }
            auth = OutboundAuth::bearer(token);
        } else if by_url
            && let Some(token) = env_bearer.map(|t| t.trim().to_owned())
            && !token.is_empty()
        {
            auth = OutboundAuth::bearer(token);
        }
        Ok((upstream, auth))
    }

    /// A client configured as this target says.
    pub fn client(&self, mode: ConnectMode) -> ClientBuilder {
        ClientBuilder::new("turbomcp-cli", env!("CARGO_PKG_VERSION"))
            .with_connect_mode(mode)
            .with_timeout(Duration::from_secs(self.timeout))
    }

    /// Connect, negotiating as `--mode` says.
    pub async fn connect(&self) -> Result<Connected> {
        let (upstream, auth) = self.upstream().context(crate::Failure::Usage)?;
        self.connect_as(&upstream, &auth, self.mode.into()).await
    }

    /// Connect to `upstream` with `auth` (what [`upstream`](Self::upstream)
    /// resolved), negotiating with `mode`: the gateway's own connect, so a
    /// command starts with the same environment policy, and headers get the
    /// same handling, as under `turbomcp proxy`.
    pub async fn connect_as(
        &self,
        upstream: &Upstream,
        auth: &OutboundAuth,
        mode: ConnectMode,
    ) -> Result<Connected> {
        let timeout = Duration::from_secs(self.timeout);
        let connect_fut = async {
            match self.network_policy {
                Some(TargetNetworkPolicy::PublicOnly) => {
                    turbomcp::proxy::connect_with_policy(
                        upstream,
                        self.client(mode),
                        auth,
                        turbomcp::proxy::NetworkPolicy::public_only(),
                    )
                    .await
                }
                Some(TargetNetworkPolicy::Default) => {
                    turbomcp::proxy::connect_with_policy(
                        upstream,
                        self.client(mode),
                        auth,
                        turbomcp::proxy::NetworkPolicy::default(),
                    )
                    .await
                }
                None => turbomcp::proxy::connect(upstream, self.client(mode), auth).await,
            }
        };
        let (client, child) = tokio::time::timeout(timeout, connect_fut)
            .await
            .map_err(|_| {
                anyhow::anyhow!("timed out connecting after {timeout:?}")
                    .context(crate::Failure::Connect)
            })?
            .map_err(|e| {
                let spawned = !matches!(e, turbomcp::proxy::ProxyError::Spawn { .. });
                let e = anyhow::Error::new(e).context(crate::Failure::Connect);
                match self.env_hint(upstream) {
                    Some(hint) if spawned => e.context(hint),
                    _ => e,
                }
            })?;
        Ok(Connected { client, child })
    }

    /// What to suggest when a command server started but didn't complete
    /// the handshake: it most often exited for want of a token this
    /// environment has and `--inherit-env` didn't pass.
    fn env_hint(&self, upstream: &Upstream) -> Option<crate::Hint> {
        match upstream {
            Upstream::Stdio { inherit, .. } if *inherit != Inherit::All => Some(crate::Hint(
                "a command server inherits only the variables a program needs to run \
                 (`--inherit-env`); if it needs a token or other setting from this \
                 environment, pass it with `--env KEY`",
            )),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Line {
        #[command(flatten)]
        target: Target,
    }

    fn target(args: &[&str]) -> Target {
        Line::try_parse_from(std::iter::once("turbomcp").chain(args.iter().copied()))
            .unwrap()
            .target
    }

    fn none(_: &str) -> Option<std::ffi::OsString> {
        None
    }

    fn token(auth: &OutboundAuth) -> Option<&str> {
        match auth {
            OutboundAuth::Static(token) => Some(token.as_str()),
            _ => None,
        }
    }

    /// `TURBOMCP_BEARER` goes to a server given by URL, unless an option
    /// gives a token. A command can't take one, and a configured server
    /// keeps its own `auth`, so neither gets it, and neither is refused for
    /// it.
    #[test]
    fn the_bearer_from_the_environment_goes_only_to_a_url() {
        let env = || Some("from-env".to_owned());
        let url = "https://mcp.example.com/mcp";

        let (_, auth) = target(&[url]).upstream_with(env(), none).unwrap();
        assert_eq!(token(&auth), Some("from-env"));
        let (_, auth) = target(&["wss://mcp.example.com/ws"])
            .upstream_with(env(), none)
            .unwrap();
        assert_eq!(token(&auth), Some("from-env"));
        let (_, auth) = target(&["--bearer", "flag", url])
            .upstream_with(env(), none)
            .unwrap();
        assert_eq!(token(&auth), Some("flag"));
        let (_, auth) = target(&[url])
            .upstream_with(Some("  ".to_owned()), none)
            .unwrap();
        assert_eq!(token(&auth), None);

        let (upstream, auth) = target(&["./server", "--verbose"])
            .upstream_with(env(), none)
            .unwrap();
        assert!(matches!(upstream, Upstream::Stdio { .. }));
        assert_eq!(token(&auth), None);

        let path =
            std::env::temp_dir().join(format!("turbomcp-cli-target-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"mcpServers": {
                "own": {"url": "https://a.example.com/mcp", "turbomcp": {"auth": {"bearer": "configured"}}},
                "none": {"url": "https://b.example.com/mcp"}
            }}"#,
        )
        .unwrap();
        let config = path.to_string_lossy();
        let (_, auth) = target(&["--config", &config, "--server", "own"])
            .upstream_with(env(), none)
            .unwrap();
        assert_eq!(token(&auth), Some("configured"));
        let (_, auth) = target(&["--config", &config, "--server", "none"])
            .upstream_with(env(), none)
            .unwrap();
        assert_eq!(token(&auth), None);
        let _ = std::fs::remove_file(&path);
    }

    /// `--env` sets a command server's variables, as given or from this
    /// environment, on top of what `--inherit-env` passes; a variable that
    /// isn't set here, or a URL server, is refused.
    #[test]
    fn env_reaches_a_command_server() {
        let here = |key: &str| (key == "GITHUB_TOKEN").then(|| "from-here".into());
        let (upstream, _) = target(&["-e", "GITHUB_TOKEN", "--env", "MODE=a=b", "npx", "server"])
            .upstream_with(None, here)
            .unwrap();
        let Upstream::Stdio { env, .. } = upstream else {
            panic!("not stdio: {upstream:?}");
        };
        assert_eq!(
            env.get("GITHUB_TOKEN").map(String::as_str),
            Some("from-here")
        );
        assert_eq!(env.get("MODE").map(String::as_str), Some("a=b"));

        let unset = target(&["--env", "MISSING", "npx", "server"])
            .upstream_with(None, here)
            .unwrap_err();
        assert!(format!("{unset:#}").contains("MISSING"), "{unset:#}");
        assert!(
            target(&["--env", "=x", "npx"])
                .upstream_with(None, here)
                .is_err()
        );
        assert!(
            target(&["--env", "A=b", "https://mcp.example.com/mcp"])
                .upstream_with(None, here)
                .is_err()
        );
    }

    #[test]
    fn oversized_bearer_file_and_zero_timeout_are_rejected() {
        let path =
            std::env::temp_dir().join(format!("turbomcp-cli-bearer-{}.txt", std::process::id()));
        std::fs::write(&path, "t".repeat(16 * 1024 + 1)).unwrap();
        let path_str = path.to_string_lossy();
        let err = target(&["--bearer-file", &path_str, "https://mcp.example.com/mcp"])
            .upstream_with(None, none)
            .err()
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(format!("{err:#}").contains("limit"), "{err:#}");

        assert!(
            Line::try_parse_from(["turbomcp", "--timeout", "0", "https://mcp.example.com/mcp"])
                .is_err()
        );
    }
}
