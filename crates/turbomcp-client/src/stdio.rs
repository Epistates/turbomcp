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
    let mut child = spawn_with_shim_fallback(command).map_err(ClientError::Spawn)?;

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

/// Default Windows `PATHEXT` extensions consulted when the environment does
/// not specify `PATHEXT`.
#[cfg(any(windows, test))]
const DEFAULT_WINDOWS_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Spawn `command`, falling back on Windows to resolving `.cmd`/`.bat`/`.exe`
/// shims along the child's effective `PATH` + `PATHEXT` when `CreateProcess`
/// reports `NotFound` (which happens for `npx`, `uvx`, and similar shims).
fn spawn_with_shim_fallback(mut command: Command) -> std::io::Result<tokio::process::Child> {
    match command.spawn() {
        Ok(child) => Ok(child),
        #[cfg(windows)]
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let std_cmd = command.as_std();
            let program = std_cmd.get_program();
            let path = std_cmd
                .get_envs()
                .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATH"))
                .and_then(|(_, v)| v.map(std::ffi::OsStr::to_os_string))
                .or_else(|| std::env::var_os("PATH"));
            let pathext = std_cmd
                .get_envs()
                .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATHEXT"))
                .and_then(|(_, v)| v.map(std::ffi::OsStr::to_os_string))
                .or_else(|| std::env::var_os("PATHEXT"));
            let Some(resolved) =
                resolve_program_in_path(program, path.as_deref(), pathext.as_deref())
            else {
                return Err(err);
            };
            let mut rebuilt = Command::new(resolved);
            rebuilt.args(std_cmd.get_args());
            rebuilt.env_clear();
            for (k, v) in std_cmd.get_envs() {
                if let Some(v) = v {
                    rebuilt.env(k, v);
                }
            }
            if let Some(dir) = std_cmd.get_current_dir() {
                rebuilt.current_dir(dir);
            }
            rebuilt
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped());
            rebuilt.spawn()
        }
        Err(err) => Err(err),
    }
}

/// Resolve a bare program name against `path` using Windows `PATHEXT`
/// extensions (`.COM`, `.EXE`, `.BAT`, `.CMD`, …). Returns `None` when
/// `program` already contains a path separator/drive prefix or no matching
/// file exists.
#[cfg(any(windows, test))]
fn resolve_program_in_path(
    program: &std::ffi::OsStr,
    path: Option<&std::ffi::OsStr>,
    pathext: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    let raw = program.to_string_lossy();
    if raw.is_empty() || raw.contains(['/', '\\', ':']) {
        return None;
    }
    let path = path?;
    let exts_owned = pathext
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_WINDOWS_PATHEXT.to_owned());
    let exts: Vec<&str> = exts_owned
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    let has_known_ext = exts
        .iter()
        .any(|ext| raw.len() > ext.len() && raw[raw.len() - ext.len()..].eq_ignore_ascii_case(ext));

    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if has_known_ext {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
            continue;
        }
        for ext in &exts {
            let mut name = program.to_os_string();
            name.push(ext);
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return Some(candidate);
            }
            // On case-sensitive filesystems (and tests on Unix), also check
            // the lowercased extension (`npx.cmd`).
            let lower = ext.to_ascii_lowercase();
            if lower != *ext {
                let mut lower_name = program.to_os_string();
                lower_name.push(&lower);
                let lower_candidate = dir.join(&lower_name);
                if lower_candidate.is_file() {
                    return Some(lower_candidate);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn resolve_program_in_path_finds_cmd_and_bat_shims() {
        let dir =
            std::env::temp_dir().join(format!("turbomcp-client-shim-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let npx_cmd = dir.join("npx.cmd");
        let tool_bat = dir.join("tool.BAT");
        std::fs::write(&npx_cmd, "@echo off\r\n").unwrap();
        std::fs::write(&tool_bat, "@echo off\r\n").unwrap();

        let path = std::env::join_paths([&dir]).unwrap();
        let resolved_npx = resolve_program_in_path(OsStr::new("npx"), Some(path.as_os_str()), None)
            .expect("npx.cmd resolved");
        assert!(resolved_npx.is_file());
        assert_eq!(
            resolved_npx
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase(),
            "npx.cmd"
        );

        let resolved_bat =
            resolve_program_in_path(OsStr::new("tool"), Some(path.as_os_str()), None)
                .expect("tool.BAT resolved");
        assert!(resolved_bat.is_file());
        assert_eq!(
            resolved_bat
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase(),
            "tool.bat"
        );

        // Explicit paths with separators are left untouched.
        assert_eq!(
            resolve_program_in_path(OsStr::new("./npx"), Some(path.as_os_str()), None),
            None
        );
        // Unknown commands return None.
        assert_eq!(
            resolve_program_in_path(OsStr::new("missing-bin"), Some(path.as_os_str()), None),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
