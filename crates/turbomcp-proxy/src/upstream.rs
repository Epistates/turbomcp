//! Where a [`RemoteServer`](crate::RemoteServer) connects, and how it
//! authenticates there.

use std::collections::BTreeMap;
use std::path::PathBuf;

use zeroize::Zeroizing;

/// An upstream MCP server: a command to launch over stdio, or an endpoint.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Upstream {
    /// A server launched as a child process, speaking newline-delimited
    /// JSON-RPC on its stdin and stdout.
    ///
    /// Nothing runs unless the operator names it: there is no implicit
    /// command, shell, or `PATH` search beyond the OS's own for `command`.
    #[non_exhaustive]
    Stdio {
        /// The program.
        command: String,
        /// Its arguments.
        args: Vec<String>,
        /// Variables set for it, on top of what it inherits.
        env: BTreeMap<String, String>,
        /// What it inherits of the proxy's environment.
        inherit: Inherit,
        /// Its working directory, when not the proxy's.
        cwd: Option<PathBuf>,
    },
    /// A Streamable HTTP endpoint (feature `http`).
    #[cfg(feature = "http")]
    #[non_exhaustive]
    Http {
        /// The MCP endpoint URL.
        url: String,
        /// Headers sent with every request (an API key, a tenant), beside
        /// the [`OutboundAuth`] credential.
        headers: BTreeMap<String, String>,
    },
    /// A WebSocket endpoint (feature `websocket`).
    #[cfg(feature = "websocket")]
    #[non_exhaustive]
    WebSocket {
        /// The `ws://` or `wss://` URL.
        url: String,
        /// Headers sent with the upgrade.
        headers: BTreeMap<String, String>,
    },
}

impl core::fmt::Debug for Upstream {
    /// Never renders `env`: it is where operators put upstream secrets.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                inherit,
                cwd,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &env.keys().collect::<Vec<_>>())
                .field("inherit", inherit)
                .field("cwd", cwd)
                .finish(),
            #[cfg(feature = "http")]
            // Header values are where API keys go: names only.
            Self::Http { url, headers } => f
                .debug_struct("Http")
                .field("url", url)
                .field("headers", &headers.keys().collect::<Vec<_>>())
                .finish(),
            #[cfg(feature = "websocket")]
            Self::WebSocket { url, headers } => f
                .debug_struct("WebSocket")
                .field("url", url)
                .field("headers", &headers.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

impl Upstream {
    /// Launch `command` with `args` over stdio.
    pub fn stdio<I, S>(command: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Stdio {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
            inherit: Inherit::default(),
            cwd: None,
        }
    }

    /// Connect to the Streamable HTTP endpoint at `url`.
    #[cfg(feature = "http")]
    #[cfg_attr(docsrs, doc(cfg(feature = "http")))]
    pub fn http(url: impl Into<String>) -> Self {
        Self::Http {
            url: url.into(),
            headers: BTreeMap::new(),
        }
    }

    /// Connect to the WebSocket endpoint at `url`.
    #[cfg(feature = "websocket")]
    #[cfg_attr(docsrs, doc(cfg(feature = "websocket")))]
    pub fn websocket(url: impl Into<String>) -> Self {
        Self::WebSocket {
            url: url.into(),
            headers: BTreeMap::new(),
        }
    }

    /// Set an environment variable for a stdio upstream (ignored otherwise).
    #[must_use]
    // Irrefutable when only stdio upstreams are compiled in.
    #[allow(irrefutable_let_patterns)]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        if let Self::Stdio { env, .. } = &mut self {
            env.insert(key.into(), value.into());
        }
        self
    }

    /// Send header `name: value` with every request to an HTTP upstream, or
    /// with a WebSocket upstream's upgrade (ignored for stdio). Protocol
    /// headers (`Authorization`, `Mcp-*`) and hop-by-hop headers are refused at
    /// connect time; pass bearer tokens via [`OutboundAuth`] instead.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let _ = (&name, &value);
        match &mut self {
            Self::Stdio { .. } => {}
            #[cfg(feature = "http")]
            Self::Http { headers, .. } => {
                headers.insert(name.into(), value.into());
            }
            #[cfg(feature = "websocket")]
            Self::WebSocket { headers, .. } => {
                headers.insert(name.into(), value.into());
            }
        }
        self
    }

    /// Choose what a stdio upstream inherits of the proxy's environment
    /// (default [`Inherit::Safe`]; ignored otherwise).
    #[must_use]
    #[allow(irrefutable_let_patterns)]
    pub fn with_inherited_env(mut self, what: Inherit) -> Self {
        if let Self::Stdio { inherit, .. } = &mut self {
            *inherit = what;
        }
        self
    }

    /// Run a stdio upstream in `dir` (ignored otherwise).
    #[must_use]
    #[allow(irrefutable_let_patterns)]
    pub fn with_cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        if let Self::Stdio { cwd, .. } = &mut self {
            *cwd = Some(dir.into());
        }
        self
    }

    /// The URL an OAuth authorization is for: an HTTP upstream's endpoint.
    /// The OAuth grants are refused for any other upstream
    /// (`connect::check_auth`), so none has one.
    #[cfg(feature = "oauth")]
    pub(crate) fn resource(&self) -> Option<String> {
        match self {
            Self::Http { url, .. } => Some(url.clone()),
            _ => None,
        }
    }

    /// A short label for logs and errors, which reach downstream callers.
    /// A URL loses its user info, query and fragment: SaaS endpoints put API
    /// keys there, and an upstream that is down must not hand one to every
    /// caller in an error message.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Stdio { command, .. } => format!("stdio:{command}"),
            #[cfg(feature = "http")]
            Self::Http { url, .. } => redacted_url(url),
            #[cfg(feature = "websocket")]
            Self::WebSocket { url, .. } => redacted_url(url),
        }
    }
}

/// Convert a `ws://` or `wss://` URL to its `http://` / `https://` equivalent
/// case-insensitively on the scheme prefix only (never corrupting a hostname or
/// path that contains `ws`).
#[cfg(feature = "websocket")]
pub(crate) fn ws_to_http_url(url: &str) -> String {
    if let Some(rest) = url.get(6..)
        && url[..6].eq_ignore_ascii_case("wss://")
    {
        format!("https://{rest}")
    } else if let Some(rest) = url.get(5..)
        && url[..5].eq_ignore_ascii_case("ws://")
    {
        format!("http://{rest}")
    } else {
        url.to_owned()
    }
}

/// `scheme://host[:port]` of `url`, and nothing a secret could hide in: no
/// user info, path, query or fragment (`https://mcp.vendor.example/s/<key>`
/// and `…?api_key=…` are both common).
#[cfg(feature = "http")]
fn redacted_url(url: &str) -> String {
    match url.parse::<http::Uri>() {
        Ok(uri) => {
            let port = uri.port_u16().map(|p| format!(":{p}")).unwrap_or_default();
            format!(
                "{}://{}{port}",
                uri.scheme_str().unwrap_or("?"),
                uri.host().unwrap_or("?")
            )
        }
        Err(_) => "upstream (unparseable URL)".to_owned(),
    }
}

/// What a stdio upstream inherits of the proxy's environment.
///
/// A proxy's environment tends to hold its own secrets (cloud credentials,
/// API keys, registry tokens), and an upstream is often a third-party package
/// fetched at launch, so by default it gets only what a program needs to run:
/// the variables the official MCP SDKs pass on, and nothing else. Give it
/// more by name with [`Upstream::with_env`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Inherit {
    /// `HOME`, `LOGNAME`, `PATH`, `SHELL`, `TERM` and `USER` (on Windows,
    /// `APPDATA`, `HOMEDRIVE`, `HOMEPATH`, `LOCALAPPDATA`, `PATH`,
    /// `PROCESSOR_ARCHITECTURE`, `SYSTEMDRIVE`, `SYSTEMROOT`, `TEMP`,
    /// `USERNAME`, `USERPROFILE` and `PROGRAMFILES`): the official SDKs'
    /// list. A value that is an exported shell function is never passed on.
    #[default]
    Safe,
    /// Everything (the operator vouches for the upstream).
    All,
    /// Nothing but what [`Upstream::with_env`] sets.
    Nothing,
}

impl Inherit {
    /// The variables [`Inherit::Safe`] passes on.
    pub(crate) const SAFE: &'static [&'static str] = if cfg!(windows) {
        &[
            "APPDATA",
            "HOMEDRIVE",
            "HOMEPATH",
            "LOCALAPPDATA",
            "PATH",
            "PROCESSOR_ARCHITECTURE",
            "SYSTEMDRIVE",
            "SYSTEMROOT",
            "TEMP",
            "USERNAME",
            "USERPROFILE",
            "PROGRAMFILES",
        ]
    } else {
        &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"]
    };
}

/// How the proxy authenticates to an upstream, as itself.
///
/// The downstream caller's own token is never forwarded: the authorization
/// specification forbids passing through the token a server received ("MUST
/// NOT pass through the token it received from the MCP client").
#[derive(Clone, Default)]
#[non_exhaustive]
pub enum OutboundAuth {
    /// No credentials (a local stdio server, a public endpoint).
    #[default]
    None,
    /// A fixed bearer token from configuration, presented on every request
    /// to an HTTP or WebSocket upstream. Wiped from memory when dropped.
    Static(Zeroizing<String>),
    /// OAuth client credentials (RFC 6749 §4.4) at the upstream's own
    /// authorization server, found by its discovery: the proxy calls as
    /// itself, with a token bound to the upstream, re-granted when it
    /// expires, on a `401`, and with wider scopes on a
    /// `403 insufficient_scope` (feature `oauth`). For an HTTP upstream
    /// only: with a WebSocket upstream, connecting fails with
    /// [`ProxyError::Config`](crate::ProxyError::Config); give one a
    /// [`Static`](Self::Static) token.
    #[cfg(feature = "oauth")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oauth")))]
    ClientCredentials(ServiceAccount),
    /// OAuth token exchange (RFC 8693) at the upstream's authorization
    /// server: each caller's token, as the gateway's authenticator retained
    /// it (`ResourceServer::with_token_retention`), is exchanged for one issued for
    /// the upstream, so the upstream sees who is calling without the
    /// caller's token ever reaching it. Each caller gets its own connection
    /// ([`UpstreamKey::Principal`](crate::UpstreamKey::Principal) by
    /// default; `Global` is refused), the gateway holds callers to the
    /// upstream tools' declared scopes by default, and the connection made
    /// at startup to learn what the upstream serves uses the account's
    /// client credentials and serves no caller (feature `oauth`). For an
    /// HTTP upstream only, as for
    /// [`ClientCredentials`](Self::ClientCredentials).
    #[cfg(feature = "oauth")]
    #[cfg_attr(docsrs, doc(cfg(feature = "oauth")))]
    TokenExchange(ServiceAccount),
}

/// The proxy's own OAuth client at an upstream's authorization server: a
/// confidential client, registered there ahead of time. `Debug` never
/// renders the secret, which is wiped from memory when dropped.
#[cfg(feature = "oauth")]
#[cfg_attr(docsrs, doc(cfg(feature = "oauth")))]
#[derive(Clone)]
pub struct ServiceAccount {
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    pub(crate) client_secret: Zeroizing<String>,
    pub(crate) scopes: Option<Vec<String>>,
}

#[cfg(feature = "oauth")]
impl core::fmt::Debug for ServiceAccount {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ServiceAccount")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "oauth")]
impl ServiceAccount {
    /// Client `client_id` at the authorization server `issuer`,
    /// authenticated by `client_secret`.
    ///
    /// The secret (and, under [`OutboundAuth::TokenExchange`], each caller's
    /// token) goes to `issuer` and nowhere else: an upstream whose protected
    /// resource metadata names another authorization server is refused, so a
    /// compromised or hostile upstream can't collect them.
    pub fn new(
        issuer: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        Self {
            issuer: issuer.into(),
            client_id: client_id.into(),
            client_secret: Zeroizing::new(client_secret.into()),
            scopes: None,
        }
    }

    /// Ask for `scopes` (default: what the upstream's challenge names, else
    /// what its metadata advertises).
    #[must_use]
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = Some(scopes.into_iter().map(Into::into).collect());
        self
    }

    pub(crate) fn credentials(&self) -> turbomcp_auth::client::ClientCredentials {
        let mut credentials =
            turbomcp_auth::client::ClientCredentials::public(self.client_id.clone());
        credentials.client_secret = Some(self.client_secret.clone());
        credentials
    }
}

impl core::fmt::Debug for OutboundAuth {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Static(_) => f.write_str("Static(<redacted>)"),
            #[cfg(feature = "oauth")]
            Self::ClientCredentials(account) => {
                f.debug_tuple("ClientCredentials").field(account).finish()
            }
            #[cfg(feature = "oauth")]
            Self::TokenExchange(account) => f.debug_tuple("TokenExchange").field(account).finish(),
        }
    }
}

impl OutboundAuth {
    /// A fixed bearer token.
    pub fn bearer(token: impl Into<String>) -> Self {
        Self::Static(Zeroizing::new(token.into()))
    }
}

#[cfg(all(test, feature = "http"))]
mod tests {
    use super::*;

    /// A label reaches downstream callers in errors: nothing an upstream URL
    /// can carry a secret in survives into it.
    #[test]
    fn a_url_label_keeps_no_secret() {
        let label = |url: &str| Upstream::http(url).label();
        assert_eq!(
            label("https://user:pw@mcp.vendor.example/s/ab12cd34?api_key=K"),
            "https://mcp.vendor.example"
        );
        assert_eq!(label("http://127.0.0.1:8080/mcp"), "http://127.0.0.1:8080");
    }
}
