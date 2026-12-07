//! What a server spawned by `connect_child` inherits of this process's
//! environment: the variables a program needs to run, and what the command
//! sets itself, but none of the host's secrets.
#![cfg(all(unix, feature = "stdio"))]

use tokio::process::Command;
use turbomcp_client::{ClientBuilder, ConnectMode, connect_child};

/// A "server" that answers `initialize` with what it can see of three
/// variables in its `serverInfo.name`, then waits for its input to close.
fn reporting_server() -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(
        r#"read line
printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"%s|%s|%s","version":"1"}}}\n' "${CARGO_PKG_NAME:-absent}" "${GIVEN:-absent}" "${PATH:+path}"
cat >/dev/null"#,
    );
    command
}

/// `CARGO_PKG_NAME` stands in for a secret (it is in this test's
/// environment, and on no allowlist): the child doesn't get it, gets `PATH`,
/// and gets what the command set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_server_gets_only_the_safe_environment() {
    assert!(
        std::env::var_os("CARGO_PKG_NAME").is_some(),
        "cargo sets CARGO_PKG_NAME for the test process"
    );
    let mut command = reporting_server();
    command.env("GIVEN", "yes");
    let (client, process) = connect_child(
        ClientBuilder::new("env", "1.0.0").with_connect_mode(ConnectMode::Stateful),
        command,
    )
    .await
    .expect("handshake");
    let name = client.server_info().expect("server info").name.clone();
    client.close().await;
    drop(process);
    assert_eq!(name, "absent|yes|path");
}

/// Passing the whole environment is one explicit line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_passes_its_environment_keeps_it() {
    let mut command = reporting_server();
    command.envs(std::env::vars_os());
    let (client, process) = connect_child(
        ClientBuilder::new("env", "1.0.0").with_connect_mode(ConnectMode::Stateful),
        command,
    )
    .await
    .expect("handshake");
    let name = client.server_info().expect("server info").name.clone();
    client.close().await;
    drop(process);
    assert_eq!(name, "turbomcp-client|absent|path");
}

/// A command that can't be started is a `Spawn` error carrying the I/O
/// error, so a host can tell a bad command (`NotFound`) from a server that
/// misbehaved. It used to be a `Protocol` string.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_cannot_start_is_a_spawn_error() {
    let err = connect_child(
        ClientBuilder::new("env", "1.0.0"),
        Command::new("/nonexistent/mcp-server"),
    )
    .await
    .expect_err("there is no such program");
    match err {
        turbomcp_client::ClientError::Spawn(io) => {
            assert_eq!(io.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected a spawn error, got {other:?}"),
    }
}

/// A server that dies during the handshake is reported with its exit
/// status and, when its stderr was piped, the end of what it wrote there.
/// It used to be a bare `Closed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_exits_during_the_handshake_says_why() {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("echo 'no config file at ~/.server.toml' >&2; exit 3")
        .stderr(std::process::Stdio::piped());
    let err = connect_child(
        ClientBuilder::new("env", "1.0.0").with_connect_mode(ConnectMode::Stateful),
        command,
    )
    .await
    .expect_err("the server exits");
    match err {
        turbomcp_client::ClientError::ServerExited { status, stderr } => {
            assert_eq!(status.code(), Some(3));
            assert_eq!(stderr.as_deref(), Some("no config file at ~/.server.toml"));
        }
        other => panic!("expected the exit to be reported, got {other:?}"),
    }
}
