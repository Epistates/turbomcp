//! `connect_child` smoke test: spawn the `hello_world` example as a real
//! subprocess, run the handshake over its stdio, exercise one tool call, and
//! tear the child down. This is the common local-MCP deployment shape — a
//! client that owns the server process — end to end.

use serde_json::{Map, json};
use tokio::process::Command;
use turbomcp::client::{ClientBuilder, connect_child};

use crate::support;

use support::example_bin;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_child_spawns_handshakes_and_calls() {
    let (client, server) = connect_child(
        ClientBuilder::new("child-smoke", "1.0.0"),
        Command::new(example_bin("hello_world")),
    )
    .await
    .expect("spawn + handshake");

    assert_eq!(client.server_info().expect("server info").name, "hello");

    let tools = client.list_tools().await.expect("list_tools");
    assert_eq!(tools.tools.len(), 1);
    assert_eq!(tools.tools[0].name, "hello");

    let mut args = Map::new();
    args.insert("name".into(), json!("world"));
    let result = client
        .call_tool("hello")
        .arguments(args)
        .await
        .expect("call_tool");
    match &result.content[0] {
        turbomcp::neutral::Content::Text { text, .. } => assert_eq!(text, "Hello, world!"),
        other => panic!("expected text content, got {other:?}"),
    }

    // The spec's shutdown: close the input, and the server exits on its own.
    client.close().await;
    let started = std::time::Instant::now();
    server.shutdown().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "the server exited when its stdin closed, with no signal needed"
    );
}

/// A token-triggered shutdown ends the process promptly even while the client
/// holds stdin open. tokio's own stdin reads on the blocking pool with a read
/// that can't be cancelled, and dropping the runtime waits for it: `serve`
/// returned, then `main` hung until the client wrote again, so clients had to
/// kill the server.
#[cfg(unix)]
#[test]
fn a_signalled_stdio_server_exits_with_stdin_still_open() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new(example_bin("graceful_shutdown"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the example");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // A round trip first: the server is up and its signal handler installed,
    // so the signal below is handled rather than killing the process outright.
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "t", "version": "1" },
        }
    });
    writeln!(stdin, "{init}").unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(line.contains("\"result\""), "initialize answered: {line}");

    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    // `stdin` is still open here.
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(exit) = child.try_wait().unwrap() {
            break exit;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the server did not exit with stdin held open");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(exit.success(), "a clean, handled shutdown: {exit:?}");
    drop(stdin);
}
