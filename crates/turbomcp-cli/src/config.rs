//! The server list MCP hosts already share: `{"mcpServers": {name: entry}}`
//! (Claude Desktop, Cursor, Windsurf, Gemini CLI), `{"servers": …}` (VS
//! Code's `mcp.json`), or `{"mcp": {"servers": …}}` (VS Code's
//! `settings.json`). Comments and trailing commas are allowed, as VS Code
//! writes them.
//!
//! An entry is a command (`command`, `args`, `env`, `envFile`, `cwd`) or an
//! endpoint (`url`, `headers`, and a `type` of `http`/`streamable-http` or
//! `ws`/`websocket`, inferred from the URL when absent). Windsurf's
//! `serverUrl` and Gemini CLI's `httpUrl` are read as `url`; Gemini CLI's
//! own `url` names an HTTP+SSE server, which this command doesn't speak, so
//! give such a server's Streamable HTTP endpoint instead. `envFile` is a
//! `.env` file whose variables the command gets, under those in `env`. In any string,
//! `${VAR}` and `${env:VAR}` are replaced from the environment (`${VAR:-x}`
//! falls back to `x`), `${workspaceFolder}` by the directory the command
//! runs in, `${userHome}` by the home directory, and `${pathSeparator}` (or
//! `${/}`) by the platform's, so secrets can stay out of the file. Entries
//! with `"disabled": true` are skipped; fields other hosts add are ignored.
//!
//! Each entry is read on its own: one this command can't use (the retired
//! `sse` transport, a typo) is skipped with its reason rather than failing
//! the file, unless it was asked for by name.
//!
//! Beyond what hosts write, an entry may say how the gateway treats it, in
//! a `turbomcp` object of its own, so the keys can't collide with those
//! other hosts give the same names (Gemini CLI's `timeout` is in
//! milliseconds):
//!
//! ```json
//! "turbomcp": {
//!   "inherit": "safe",            // what a command inherits: safe | all | none
//!   "timeout": 120,               // seconds an upstream may go silent on a call
//!   "key": "principal",           // connection per: global | principal | session
//!   "forwardSampling": false,     // let it run the caller's model
//!   "forwardRoots": false,        // let it see the caller's roots
//!   "tags": ["internal"],         // added to each component's `_meta`
//!   "auth": { "bearer": "${TOKEN}" }
//! }
//! ```
//!
//! An unknown key inside `turbomcp` is an error for that entry, since it is
//! this command's own namespace and an unknown key there is a typo.
//!
//! `auth` is one of `{"bearer": token}`, `{"clientCredentials": account}` or
//! `{"tokenExchange": account}` (the two OAuth grants for a server given by an
//! HTTP `url` only), an account being `{"issuer", "clientId",
//! "clientSecret", "scopes"?}`.
//!
//! The `"Authorization": "Bearer …"` header hosts write for a remote's token
//! means the same as `"auth": {"bearer": …}`: the gateway presents it as the
//! server's credential. Give one or the other, not both. Other schemes
//! (`Basic`, say) aren't supported.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use turbomcp::proxy::{Inherit, OutboundAuth, ServiceAccount, Upstream, UpstreamKey};

#[derive(Deserialize)]
struct File {
    #[serde(rename = "mcpServers", alias = "servers")]
    servers: Option<BTreeMap<String, Value>>,
    mcp: Option<Section>,
}

#[derive(Deserialize)]
struct Section {
    servers: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    env_file: Option<String>,
    cwd: Option<String>,
    #[serde(alias = "serverUrl", alias = "httpUrl")]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    turbomcp: Gateway,
}

/// An entry's `turbomcp` object: how the gateway treats the server.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Gateway {
    inherit: Option<String>,
    timeout: Option<u64>,
    key: Option<String>,
    #[serde(default)]
    forward_sampling: bool,
    #[serde(default)]
    forward_roots: bool,
    #[serde(default)]
    tags: Vec<String>,
    auth: Option<Auth>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum Auth {
    Bearer(String),
    ClientCredentials(Account),
    TokenExchange(Account),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Account {
    issuer: String,
    client_id: String,
    client_secret: String,
    scopes: Option<Vec<String>>,
}

/// One configured server.
pub struct Server {
    pub name: String,
    pub upstream: Upstream,
    /// How the gateway treats it.
    pub settings: Settings,
}

/// What an entry says about how the gateway treats its server.
#[derive(Default)]
pub struct Settings {
    pub auth: OutboundAuth,
    pub timeout: Option<Duration>,
    pub key: Option<UpstreamKey>,
    pub forward_sampling: bool,
    pub forward_roots: bool,
    pub tags: Vec<String>,
}

/// The servers a configuration yields, and those it had to skip.
pub struct Loaded {
    pub servers: Vec<Server>,
    /// Entries that couldn't be used, by name, with why.
    pub skipped: Vec<(String, anyhow::Error)>,
}

/// Maximum configuration file size accepted by [`load`] (4 MiB).
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum `envFile` size accepted when loading a stdio server (4 MiB).
const MAX_ENV_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// The enabled servers in the file at `path`, in name order: all of them,
/// or just those named in `only`. Relative `envFile` and `cwd` paths are
/// resolved against the parent directory of `path`.
pub fn load(path: &Path, only: &[String]) -> Result<Loaded> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let text = crate::read_limited(file, MAX_CONFIG_BYTES)
        .with_context(|| format!("reading {}", path.display()))?;
    let base_dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    parse_relative_to(&text, only, base_dir).with_context(|| format!("in {}", path.display()))
}

/// The enabled servers in `text` (see [`load`]).
///
/// # Errors
/// When `text` isn't a server list, or a server named in `only` is missing,
/// disabled, or unusable. Any other unusable entry is skipped instead.
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse(text: &str, only: &[String]) -> Result<Loaded> {
    parse_relative_to(text, only, None)
}

/// Like [`parse`], resolving relative `envFile` and `cwd` paths against
/// `base_dir` (typically the parent directory of `--config`).
pub fn parse_relative_to(text: &str, only: &[String], base_dir: Option<&Path>) -> Result<Loaded> {
    // JSON with comments and trailing commas (VS Code's JSONC), and nothing
    // looser: a file another host reads as JSON should mean the same here.
    let jsonc = jsonc_parser::ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    };
    let file: File = jsonc_parser::parse_to_serde_value(text, &jsonc)
        .context("not an mcpServers configuration")?;
    let Some(mut entries) = file.servers.or(file.mcp.map(|section| section.servers)) else {
        bail!("not an mcpServers configuration: no `mcpServers`, `servers` or `mcp.servers`");
    };
    if !only.is_empty() {
        for name in only {
            if !entries.contains_key(name) {
                bail!("no server `{name}`");
            }
        }
        entries.retain(|name, _| only.contains(name));
    }
    let mut loaded = Loaded {
        servers: Vec::new(),
        skipped: Vec::new(),
    };
    for (name, value) in entries {
        let disabled = value.get("disabled").and_then(Value::as_bool) == Some(true);
        let chosen = only.contains(&name);
        if disabled {
            if chosen {
                bail!("server `{name}` is disabled");
            }
            continue;
        }
        match into_server(&name, value, base_dir) {
            Ok(server) => loaded.servers.push(server),
            Err(e) if chosen => return Err(e).with_context(|| format!("server `{name}`")),
            Err(e) => loaded.skipped.push((name, e)),
        }
    }
    Ok(loaded)
}

fn into_server(name: &str, value: Value, base_dir: Option<&Path>) -> Result<Server> {
    let entry: Entry = serde_json::from_value(value).context("not a server entry")?;
    let settings = entry.settings()?;
    let upstream = entry.into_upstream(base_dir)?;
    if matches!(upstream, Upstream::Stdio { .. }) && !matches!(settings.auth, OutboundAuth::None) {
        bail!("`auth` is for HTTP and WebSocket servers; a command gets credentials from `env`");
    }
    Ok(Server {
        name: name.to_owned(),
        upstream,
        settings,
    })
}

/// Resolve `raw` against `base_dir` when `raw` is relative and `base_dir` is
/// non-empty; absolute paths are returned unchanged.
fn resolve_path(raw: &str, base_dir: Option<&Path>) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_relative()
        && let Some(dir) = base_dir
        && !dir.as_os_str().is_empty()
    {
        return dir.join(path);
    }
    path
}

impl Entry {
    fn settings(&self) -> Result<Settings> {
        let key = match self.turbomcp.key.as_deref() {
            None => None,
            Some("global") => Some(UpstreamKey::Global),
            Some("principal") => Some(UpstreamKey::Principal),
            Some("session") => Some(UpstreamKey::Session),
            Some(other) => bail!("unknown `key` `{other}` (global, principal or session)"),
        };
        let account = |a: &Account| -> Result<ServiceAccount> {
            let mut account = ServiceAccount::new(
                interpolate(&a.issuer)?,
                interpolate(&a.client_id)?,
                interpolate(&a.client_secret)?,
            );
            if let Some(scopes) = &a.scopes {
                account = account.with_scopes(scopes.clone());
            }
            Ok(account)
        };
        let auth = match (&self.turbomcp.auth, self.authorization()?) {
            (Some(_), Some(_)) => {
                bail!("has both an `Authorization` header and `turbomcp.auth`; give one")
            }
            (None, None) => OutboundAuth::None,
            (None, Some(header)) => OutboundAuth::bearer(bearer_token(&interpolate(header)?)?),
            (Some(Auth::Bearer(token)), None) => OutboundAuth::bearer(interpolate(token)?),
            (Some(Auth::ClientCredentials(a)), None) => {
                OutboundAuth::ClientCredentials(account(a)?)
            }
            (Some(Auth::TokenExchange(a)), None) => OutboundAuth::TokenExchange(account(a)?),
        };
        Ok(Settings {
            auth,
            timeout: self.turbomcp.timeout.map(Duration::from_secs),
            key,
            forward_sampling: self.turbomcp.forward_sampling,
            forward_roots: self.turbomcp.forward_roots,
            tags: self.turbomcp.tags.clone(),
        })
    }

    /// The entry's `Authorization` header, if it has one. Header names are
    /// case-insensitive, so two spellings of it are refused rather than one
    /// dropped.
    fn authorization(&self) -> Result<Option<&str>> {
        let mut found = self
            .headers
            .iter()
            .filter(|(name, _)| is_authorization(name));
        match (found.next(), found.next()) {
            (Some(_), Some(_)) => bail!("has more than one `Authorization` header"),
            (first, _) => Ok(first.map(|(_, value)| value.as_str())),
        }
    }

    fn into_upstream(self, base_dir: Option<&Path>) -> Result<Upstream> {
        let kind = self.kind.as_deref().map(str::to_ascii_lowercase);
        match (self.command, self.url) {
            (Some(_), Some(_)) => bail!("has both a `command` and a `url`"),
            (None, None) => bail!("has neither a `command` nor a `url`"),
            (Some(command), None) => {
                if kind.as_deref().is_some_and(|k| k != "stdio") {
                    bail!(
                        "a `command` server is `stdio`, not `{}`",
                        kind.unwrap_or_default()
                    );
                }
                if !self.headers.is_empty() {
                    bail!("has `headers`, which only an HTTP or WebSocket server takes");
                }
                let args = self
                    .args
                    .iter()
                    .map(|a| interpolate(a))
                    .collect::<Result<Vec<_>>>()?;
                let inherit = match self.turbomcp.inherit.as_deref() {
                    None | Some("safe") => Inherit::Safe,
                    Some("all") => Inherit::All,
                    Some("none") => Inherit::Nothing,
                    Some(other) => bail!("unknown `inherit` `{other}` (safe, all or none)"),
                };
                let mut upstream =
                    Upstream::stdio(interpolate(&command)?, args).with_inherited_env(inherit);
                if let Some(path) = &self.env_file {
                    let resolved = resolve_path(&interpolate(path)?, base_dir);
                    for (key, value) in env_file(&resolved)? {
                        upstream = upstream.with_env(key, value);
                    }
                }
                for (key, value) in &self.env {
                    upstream = upstream.with_env(key, interpolate(value)?);
                }
                if let Some(cwd) = &self.cwd {
                    upstream = upstream.with_cwd(resolve_path(&interpolate(cwd)?, base_dir));
                }
                Ok(upstream)
            }
            (None, Some(url)) => {
                if !self.env.is_empty()
                    || self.env_file.is_some()
                    || self.turbomcp.inherit.is_some()
                    || !self.args.is_empty()
                    || self.cwd.is_some()
                {
                    bail!(
                        "has `env`, `envFile`, `inherit`, `args` or `cwd`, which only a command \
                         server takes"
                    );
                }
                let url = interpolate(&url)?;
                let websocket = url
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
                    || url
                        .get(..6)
                        .is_some_and(|p| p.eq_ignore_ascii_case("wss://"));
                let mut upstream = match kind.as_deref() {
                    None if websocket => Upstream::websocket(url),
                    None | Some("http" | "streamable-http" | "streamablehttp") => {
                        Upstream::http(url)
                    }
                    Some("ws" | "websocket") => Upstream::websocket(url),
                    Some("sse") => bail!(
                        "uses the HTTP+SSE transport of 2024-11-05, which the current \
                         revisions replaced with Streamable HTTP; point it at the server's \
                         Streamable HTTP endpoint (type `http`)"
                    ),
                    Some(other) => bail!("has an unknown type `{other}`"),
                };
                // The `Authorization` header became the server's bearer
                // credential in `settings`.
                for (name, value) in &self.headers {
                    if !is_authorization(name) {
                        upstream = upstream.with_header(name, interpolate(value)?);
                    }
                }
                Ok(upstream)
            }
        }
    }
}

/// The variables in the `.env` file at `path`. Errors never quote a line:
/// the file holds secrets. Bounded to [`MAX_ENV_FILE_BYTES`].
fn env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let read = |e: dotenvy::Error| match e {
        dotenvy::Error::LineParse(_, at) => {
            anyhow::anyhow!("`envFile` {} can't be read at byte {at}", path.display())
        }
        dotenvy::Error::Io(e) => {
            anyhow::Error::new(e).context(format!("reading `envFile` {}", path.display()))
        }
        _ => anyhow::anyhow!("`envFile` {} can't be read", path.display()),
    };
    let file = std::fs::File::open(path)
        .with_context(|| format!("reading `envFile` {}", path.display()))?;
    let text = crate::read_limited(file, MAX_ENV_FILE_BYTES)
        .with_context(|| format!("reading `envFile` {}", path.display()))?;
    dotenvy::from_read_iter(text.as_bytes())
        .map(|item| item.map_err(read))
        .collect()
}

fn is_authorization(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
}

/// The token in an `Authorization` header's `Bearer <token>` value. The
/// scheme is case-insensitive (RFC 9110, section 11.1). Errors never quote
/// the value: it is a secret, or holds one.
fn bearer_token(value: &str) -> Result<String> {
    let value = value.trim();
    let (scheme, token) = value
        .split_once(|c: char| c.is_ascii_whitespace())
        .unwrap_or((value, ""));
    if !scheme.eq_ignore_ascii_case("bearer") {
        bail!(
            "has an `Authorization` header that isn't `Bearer <token>`; the gateway presents \
             only bearer tokens (`turbomcp.auth` also takes client credentials or token exchange)"
        );
    }
    let token = token.trim();
    if token.is_empty() {
        bail!("has an `Authorization` header with an empty bearer token");
    }
    Ok(token.to_owned())
}

/// `text` with its `${…}` variables replaced (see the module docs). Write
/// `$${…}` for a literal `${…}` (and `$$${VAR}` for a literal `$` followed by
/// `${VAR}`), and `${FOO:-${BAR}}` for nested fallbacks. A variable that isn't
/// set, with no fallback, is an error naming it, not an empty string. Errors
/// never quote `text`: it may hold a secret around the variable.
pub fn interpolate(text: &str) -> Result<String> {
    interpolate_depth(text, 0)
}

const MAX_INTERPOLATION_DEPTH: usize = 16;

fn interpolate_depth(text: &str, depth: usize) -> Result<String> {
    if depth > MAX_INTERPOLATION_DEPTH {
        bail!("variable interpolation nesting exceeds {MAX_INTERPOLATION_DEPTH} levels");
    }
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            // Count consecutive `$` signs before checking for `{`.
            let run_start = i;
            while i < bytes.len() && bytes[i] == b'$' {
                i += 1;
            }
            let dollars = i - run_start;
            if i < bytes.len() && bytes[i] == b'{' {
                // Every pair `$$` yields one literal `$`.
                for _ in 0..(dollars / 2) {
                    out.push('$');
                }
                if dollars % 2 == 0 {
                    // Even number of `$` before `{`: escaped literal `{`.
                    out.push('{');
                    i += 1;
                    continue;
                }
                // Odd number of `$`: parse matching `{ ... }` with brace depth.
                let body_start = i + 1;
                let mut brace_depth = 1usize;
                let mut j = body_start;
                while j < bytes.len() && brace_depth > 0 {
                    if bytes[j] == b'$' && j + 1 < bytes.len() && bytes[j + 1] == b'{' {
                        brace_depth += 1;
                        j += 2;
                    } else if bytes[j] == b'}' {
                        brace_depth -= 1;
                        if brace_depth == 0 {
                            break;
                        }
                        j += 1;
                    } else {
                        j += 1;
                    }
                }
                if brace_depth != 0 {
                    bail!("a `${{` is never closed");
                }
                let body = &text[body_start..j];
                out.push_str(&variable(body, depth + 1)?);
                i = j + 1;
                continue;
            }
            out.push_str(&text[run_start..i]);
            continue;
        }
        let next = text[i..].find('$').map_or(bytes.len(), |off| i + off);
        out.push_str(&text[i..next]);
        i = next;
    }
    Ok(out)
}

/// The value of one `${…}` variable, `body` being what is between the
/// braces.
fn variable(body: &str, depth: usize) -> Result<String> {
    let (name, fallback) = match body.split_once(":-") {
        Some((name, fallback)) => (name, Some(fallback)),
        None => (body, None),
    };
    let found = match name {
        "" => bail!("an empty `${{}}`"),
        "workspaceFolder" => Some(
            std::env::current_dir()
                .context("the working directory, for `${workspaceFolder}`")?
                .to_string_lossy()
                .into_owned(),
        ),
        "userHome" => std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok(),
        "pathSeparator" | "/" => Some(std::path::MAIN_SEPARATOR.to_string()),
        _ if name.starts_with("input:") => bail!(
            "`${{{name}}}` asks an editor to prompt for a value; set it in the environment \
             and write `${{env:VAR}}` instead"
        ),
        _ => std::env::var(name.strip_prefix("env:").unwrap_or(name)).ok(),
    };
    match (found, fallback) {
        // POSIX `${VAR:-fallback}` falls back when unset OR empty.
        (Some(value), Some(fallback)) if value.is_empty() => interpolate_depth(fallback, depth),
        (Some(value), _) => Ok(value),
        (None, Some(fallback)) => interpolate_depth(fallback, depth),
        (None, None) => bail!(
            "environment variable `{}` is not set",
            name.strip_prefix("env:").unwrap_or(name)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(loaded: &Loaded) -> Vec<&str> {
        loaded.servers.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn every_host_shape_parses() {
        let loaded = parse(
            r#"{
                "mcpServers": {
                    "files": { "command": "npx", "args": ["-y", "server"], "env": { "A": "b" } },
                    "remote": { "url": "https://example.com/mcp", "headers": { "X-Key": "k" } },
                    "socket": { "url": "wss://example.com/ws" },
                    "typed": { "type": "streamable-http", "url": "https://example.com/mcp" },
                    "off": { "command": "nothing", "disabled": true },
                    "extra": { "command": "x", "alwaysAllow": ["t"], "autoApprove": [] }
                }
            }"#,
            &[],
        )
        .unwrap();
        assert_eq!(
            names(&loaded),
            ["extra", "files", "remote", "socket", "typed"]
        );
        assert!(matches!(loaded.servers[1].upstream, Upstream::Stdio { .. }));
        assert!(matches!(loaded.servers[2].upstream, Upstream::Http { .. }));
        assert!(matches!(
            loaded.servers[3].upstream,
            Upstream::WebSocket { .. }
        ));
        // VS Code's `mcp.json` and `settings.json`.
        for file in [
            r#"{"servers": {"a": {"command": "x"}}}"#,
            r#"{"mcp": {"servers": {"a": {"command": "x"}}}, "editor.fontSize": 12}"#,
        ] {
            assert_eq!(names(&parse(file, &[]).unwrap()), ["a"]);
        }
    }

    /// VS Code's JSONC (comments, trailing commas), the URL keys Windsurf
    /// and Gemini CLI write, and VS Code's `envFile`, under `env`.
    #[test]
    fn what_other_hosts_write_parses() {
        let env = std::env::temp_dir().join(format!("turbomcp-cli-env-{}", std::process::id()));
        std::fs::write(&env, "# secrets\nTOKEN=from-file\nMODE=file\n").unwrap();
        let file = format!(
            r#"{{
                // VS Code's settings.json
                "editor.fontSize": 12,
                "mcp": {{
                    "servers": {{
                        /* a command */
                        "files": {{
                            "command": "npx",
                            "envFile": {env},
                            "env": {{ "MODE": "env" }},
                        }},
                        "windsurf": {{ "serverUrl": "https://a.example.com/mcp" }},
                        "gemini": {{ "httpUrl": "https://b.example.com/mcp" }},
                    }},
                }},
            }}"#,
            env = serde_json::to_string(&env.to_string_lossy()).unwrap()
        );
        let loaded = parse(&file, &[]).unwrap();
        let _ = std::fs::remove_file(&env);
        assert!(loaded.skipped.is_empty(), "{:?}", loaded.skipped);
        assert_eq!(names(&loaded), ["files", "gemini", "windsurf"]);
        let Upstream::Stdio { env, .. } = &loaded.servers[0].upstream else {
            panic!("not a command");
        };
        assert_eq!(env.get("TOKEN").map(String::as_str), Some("from-file"));
        assert_eq!(env.get("MODE").map(String::as_str), Some("env"));
        for server in &loaded.servers[1..] {
            assert!(
                matches!(server.upstream, Upstream::Http { .. }),
                "{}",
                server.name
            );
        }

        // Looser than JSONC is still refused.
        assert!(parse(r#"{"mcpServers": {'a': {"command": "x"}}}"#, &[]).is_err());
        // A line the file can't read is named by where, never quoted.
        let bad = std::env::temp_dir().join(format!("turbomcp-cli-bad-{}", std::process::id()));
        std::fs::write(&bad, "SECRET=x y z'\n").unwrap();
        let file = format!(
            r#"{{"mcpServers": {{"a": {{"command": "x", "envFile": {}}}}}}}"#,
            serde_json::to_string(&bad.to_string_lossy()).unwrap()
        );
        let error = format!("{:#}", parse(&file, &["a".into()]).err().unwrap());
        let _ = std::fs::remove_file(&bad);
        assert!(
            error.contains("envFile") && !error.contains("SECRET"),
            "{error}"
        );
    }

    #[test]
    fn relative_env_file_and_cwd_resolve_against_config_directory() {
        let dir =
            std::env::temp_dir().join(format!("turbomcp-cli-rel-config-{}", std::process::id()));
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let env_path = nested.join(".env");
        std::fs::write(&env_path, "FROM_RELATIVE_ENV=ok-value\n").unwrap();
        let cfg_path = dir.join("servers.json");
        std::fs::write(
            &cfg_path,
            r#"{
                "mcpServers": {
                    "rel": {
                        "command": "npx",
                        "envFile": "nested/.env",
                        "cwd": "nested"
                    }
                }
            }"#,
        )
        .unwrap();

        let loaded = load(&cfg_path, &[]).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(loaded.skipped.is_empty(), "{:?}", loaded.skipped);
        assert_eq!(loaded.servers.len(), 1);
        let Upstream::Stdio { env, cwd, .. } = &loaded.servers[0].upstream else {
            panic!("expected stdio upstream");
        };
        assert_eq!(
            env.get("FROM_RELATIVE_ENV").map(String::as_str),
            Some("ok-value")
        );
        assert_eq!(cwd.as_deref(), Some(nested.as_path()));
    }

    #[test]
    fn an_unusable_entry_is_skipped_unless_asked_for() {
        let file = r#"{"mcpServers": {
            "good": {"command": "x"},
            "old": {"type": "sse", "url": "https://x/sse"},
            "both": {"command": "x", "url": "https://x"},
            "empty": {},
            "typo": {"command": 7}
        }}"#;
        let loaded = parse(file, &[]).unwrap();
        assert_eq!(names(&loaded), ["good"]);
        let reasons: BTreeMap<&str, String> = loaded
            .skipped
            .iter()
            .map(|(name, e)| (name.as_str(), format!("{e:#}")))
            .collect();
        assert!(reasons["old"].contains("Streamable HTTP"), "{reasons:?}");
        assert!(reasons["both"].contains("both"), "{reasons:?}");
        assert!(reasons["empty"].contains("neither"), "{reasons:?}");
        assert!(reasons.contains_key("typo"));

        // `--only good` never looks at the others; naming a bad one fails.
        let only = parse(file, &["good".into()]).unwrap();
        assert_eq!(names(&only), ["good"]);
        assert!(only.skipped.is_empty());
        let named = format!("{:#}", parse(file, &["old".into()]).err().unwrap());
        assert!(named.contains("Streamable HTTP"), "{named}");
        assert!(parse(file, &["missing".into()]).is_err());
    }

    #[test]
    fn gateway_settings_are_read() {
        let loaded = parse(
            r#"{"mcpServers": {
                "a": {
                    "url": "https://example.com/mcp",
                    "timeout": 5000,
                    "turbomcp": {
                        "timeout": 120, "key": "session", "forwardSampling": true,
                        "tags": ["internal"], "auth": {"bearer": "t"}
                    }
                },
                "b": {"command": "x", "turbomcp": {"inherit": "none"}},
                "c": {"command": "x", "turbomcp": {"auth": {"bearer": "t"}}},
                "d": {"url": "https://example.com/mcp", "turbomcp": {"key": "everyone"}},
                "e": {"url": "https://example.com/mcp", "turbomcp": {"timout": 120}}
            }}"#,
            &[],
        )
        .unwrap();
        assert_eq!(names(&loaded), ["a", "b"]);
        let a = &loaded.servers[0].settings;
        assert_eq!(a.timeout, Some(Duration::from_secs(120)));
        assert_eq!(a.key, Some(UpstreamKey::Session));
        assert!(a.forward_sampling && !a.forward_roots);
        assert!(matches!(a.auth, OutboundAuth::Static(_)));
        assert!(matches!(
            loaded.servers[1].upstream,
            Upstream::Stdio {
                inherit: Inherit::Nothing,
                ..
            }
        ));
        let skipped: Vec<&str> = loaded.skipped.iter().map(|(n, _)| n.as_str()).collect();
        // `e` misspells a key in the gateway's own namespace. The top-level
        // `timeout` on `a` is another host's (Gemini CLI's, in milliseconds)
        // and is not read.
        assert_eq!(skipped, ["c", "d", "e"]);
    }

    #[test]
    fn an_authorization_header_is_the_servers_bearer_token() {
        // The README's example, as Claude Code, Cursor and VS Code write it.
        let loaded = parse(
            r#"{"mcpServers": {
                "issues": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Bearer ${TURBOMCP_SURELY_UNSET_VAR:-tok}" }
                },
                "lower": {
                    "url": "wss://mcp.example.com/ws",
                    "headers": { "authorization": "bearer  tok2 ", "X-Tenant": "t" }
                },
                "both": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Bearer tok" },
                    "turbomcp": { "auth": { "bearer": "other" } }
                },
                "twice": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Bearer a", "authorization": "Bearer b" }
                },
                "basic": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Basic c2VjcmV0LXZhbHVl" }
                },
                "bare": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "secret-value" }
                },
                "empty": {
                    "url": "https://mcp.example.com/mcp",
                    "headers": { "Authorization": "Bearer " }
                },
                "command": {
                    "command": "x",
                    "headers": { "Authorization": "Bearer tok" }
                }
            }}"#,
            &[],
        )
        .unwrap();
        assert_eq!(names(&loaded), ["issues", "lower"]);
        for (server, token) in loaded.servers.iter().zip(["tok", "tok2"]) {
            let OutboundAuth::Static(got) = &server.settings.auth else {
                panic!("{} has no bearer token", server.name);
            };
            assert_eq!(got.as_str(), token, "{}", server.name);
        }
        // The credential is the gateway's to present: it never goes out as a
        // plain header beside it.
        let Upstream::Http { headers, .. } = &loaded.servers[0].upstream else {
            panic!("issues is an HTTP server");
        };
        assert!(headers.is_empty(), "{:?}", headers.keys());
        let Upstream::WebSocket { headers, .. } = &loaded.servers[1].upstream else {
            panic!("lower is a WebSocket server");
        };
        assert_eq!(headers.keys().collect::<Vec<_>>(), ["X-Tenant"]);

        let reasons: BTreeMap<&str, String> = loaded
            .skipped
            .iter()
            .map(|(name, e)| (name.as_str(), format!("{e:#}")))
            .collect();
        assert!(reasons["both"].contains("give one"), "{reasons:?}");
        assert!(reasons["twice"].contains("more than one"), "{reasons:?}");
        assert!(reasons["basic"].contains("Bearer <token>"), "{reasons:?}");
        assert!(reasons["bare"].contains("Bearer <token>"), "{reasons:?}");
        assert!(reasons["empty"].contains("empty"), "{reasons:?}");
        assert!(reasons["command"].contains("`headers`"), "{reasons:?}");
        // No refusal quotes the credential it refused.
        for reason in reasons.values() {
            assert!(
                !reason.contains("secret-value") && !reason.contains("c2VjcmV0"),
                "{reason}"
            );
        }
    }

    #[test]
    fn variables_are_replaced_and_a_missing_one_is_named() {
        // PATH is set wherever the tests run.
        let path = std::env::var("PATH").unwrap();
        assert_eq!(interpolate("${PATH}").unwrap(), path);
        assert_eq!(
            interpolate("a ${env:PATH} b").unwrap(),
            format!("a {path} b")
        );
        assert_eq!(interpolate("no vars").unwrap(), "no vars");
        assert_eq!(
            interpolate("${TURBOMCP_SURELY_UNSET_VAR:-fallback}").unwrap(),
            "fallback"
        );
        assert_eq!(interpolate("${PATH:-fallback}").unwrap(), path);
        assert_eq!(
            interpolate("${workspaceFolder}").unwrap(),
            std::env::current_dir().unwrap().to_string_lossy()
        );
        assert_eq!(
            interpolate("${/}").unwrap(),
            std::path::MAIN_SEPARATOR.to_string()
        );
        let missing = interpolate("${TURBOMCP_SURELY_UNSET_VAR}").unwrap_err();
        assert!(missing.to_string().contains("TURBOMCP_SURELY_UNSET_VAR"));
        assert!(interpolate("${input:token}").is_err());
        // An error never quotes the text around the variable.
        let open = interpolate("sk-secret ${OPEN").unwrap_err();
        assert!(!format!("{open:#}").contains("sk-secret"), "{open:#}");
        // Escapes and nested fallbacks.
        assert_eq!(interpolate("$${LITERAL}").unwrap(), "${LITERAL}");
        assert_eq!(interpolate("$$${PATH}").unwrap(), format!("${path}"));
        assert_eq!(
            interpolate("${TURBOMCP_SURELY_UNSET_VAR:-${TURBOMCP_ALSO_UNSET:-nested}}").unwrap(),
            "nested"
        );
        assert_eq!(
            interpolate("${TURBOMCP_SURELY_UNSET_VAR:-$${ESCAPED}}").unwrap(),
            "${ESCAPED}"
        );
    }

    #[test]
    fn oversized_config_and_env_files_are_rejected() {
        let dir = std::env::temp_dir().join(format!("turbomcp-cli-limits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let big_config = dir.join("big.json");
        std::fs::write(&big_config, " ".repeat((MAX_CONFIG_BYTES as usize) + 1)).unwrap();
        let err = load(&big_config, &[]).err().unwrap();
        assert!(format!("{err:#}").contains("limit"), "{err:#}");

        let big_env = dir.join("big.env");
        std::fs::write(
            &big_env,
            "SECRET=".to_owned() + &"x".repeat(MAX_ENV_FILE_BYTES as usize),
        )
        .unwrap();
        let err = env_file(&big_env).unwrap_err();
        assert!(
            format!("{err:#}").contains("limit") && !format!("{err:#}").contains("SECRET"),
            "{err:#}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
