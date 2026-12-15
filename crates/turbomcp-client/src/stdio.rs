//! Connecting to a server launched as a child process over stdio — the common
//! local-MCP case (the client spawns the server and talks to its stdin/stdout).

use tokio::io::BufReader;
use tokio::process::Command;
use turbomcp_core::codec::DefaultCodec;
use turbomcp_service::io::LineTransport;

use crate::client::{Client, ClientBuilder};
use crate::error::{ClientError, ClientResult};
use crate::process::ServerProcess;

/// Spawn `command` as a child process with piped stdio, connect a [`Client`] to
/// it, and run the handshake.
///
/// Returns the connected client and the [`ServerProcess`]: close the client,
/// then [`shutdown`](ServerProcess::shutdown) the process for the spec's
/// sequence (wait, `SIGTERM`, `SIGKILL`). Dropping the process kills it. On
/// Unix the server gets its own process group, so the sequence reaches
/// whatever it starts. Its stderr is left as `command` configured it; pipe it
/// and call [`ServerProcess::with_stderr_log`] to route it into `tracing`.
///
/// The server gets only the part of this process's environment a program
/// needs to run, as the official MCP SDKs do: `HOME`, `LOGNAME`, `PATH`,
/// `SHELL`, `TERM` and `USER` (on Windows, `APPDATA`, `HOMEDRIVE`,
/// `HOMEPATH`, `LOCALAPPDATA`, `PATH`, `PROCESSOR_ARCHITECTURE`,
/// `SYSTEMDRIVE`, `SYSTEMROOT`, `TEMP`, `USERNAME`, `USERPROFILE` and
/// `PROGRAMFILES`), never one that holds an exported shell function, plus
/// whatever `command` sets with [`Command::env`] (or removes with
/// [`Command::env_remove`]). A host's environment tends to hold its own
/// secrets, and a server is often a third-party package fetched at launch.
/// To pass a variable on, set it on `command`; to pass everything,
/// `command.envs(std::env::vars_os())`.
///
/// # Errors
/// [`ClientError::Spawn`] if the process can't be started or its stdio pipes
/// can't be captured, and [`ClientError::ServerExited`] if it exits before
/// the handshake finishes; otherwise propagates the handshake failure,
/// after killing the process.
pub async fn connect_child(
    builder: ClientBuilder,
    mut command: Command,
) -> ClientResult<(Client, ServerProcess)> {
    use std::process::Stdio;

    inherit_safe_environment(&mut command);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(ClientError::Spawn)?;

    let not_captured =
        |pipe| ClientError::Spawn(std::io::Error::other(format!("{pipe} not captured")));
    let stdin = child.stdin.take().ok_or_else(|| not_captured("stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| not_captured("stdout"))?;
    // Owned from here, so a failed handshake (or a panic) kills it.
    let mut process = ServerProcess::new(child);

    // Batches only ever come from a `2025-03-26` server, whose clients must
    // accept them; a later server never sends one.
    let transport = LineTransport::new(BufReader::new(stdout), stdin, DefaultCodec).with_batches();
    match builder.connect(transport).await {
        Ok(client) => Ok((client, process)),
        // The connection closed under the handshake: a server that died
        // explains it better than `Closed` does.
        Err(ClientError::Closed) => Err(process.exited().await.unwrap_or(ClientError::Closed)),
        Err(error) => Err(error),
    }
}

/// The variables a server child inherits from this process: the official
/// MCP SDKs' list.
const INHERITED: &[&str] = if cfg!(windows) {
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

/// Give `command` only the safe part of this process's environment, the
/// variables the official MCP SDKs pass to a server they start: `HOME`,
/// `LOGNAME`, `PATH`, `SHELL`, `TERM` and `USER` (on Windows, `APPDATA`,
/// `HOMEDRIVE`, `HOMEPATH`, `LOCALAPPDATA`, `PATH`, `PROCESSOR_ARCHITECTURE`,
/// `SYSTEMDRIVE`, `SYSTEMROOT`, `TEMP`, `USERNAME`, `USERPROFILE` and
/// `PROGRAMFILES`). A value that is an exported shell function is never
/// passed on. What `command` already set or removed itself is kept.
///
/// [`connect_child`] does this to every server it starts; call it when you
/// spawn a server process yourself.
pub fn inherit_safe_environment(command: &mut Command) {
    let explicit: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = command
        .as_std()
        .get_envs()
        .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
        .collect();
    command.env_clear();
    for name in INHERITED {
        // An exported bash function (`() { …`) is code, not configuration.
        if let Some(value) = std::env::var_os(name)
            && !value.to_string_lossy().starts_with("()")
        {
            command.env(name, value);
        }
    }
    for (name, value) in explicit {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
}
