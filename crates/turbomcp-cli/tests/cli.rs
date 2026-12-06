//! The `turbomcp` binary end to end, against the facade's `hello_world`
//! example run over stdio, and against itself serving a configuration.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// The `hello_world` example, built if this run didn't build it.
///
/// The target dir is the nearest ancestor of this test binary holding cargo's
/// `.rustc_info.json` or its `CACHEDIR.TAG` (cargo writes the tag only when it
/// creates the directory itself). Counting levels up from the binary stopped
/// working in Rust 1.100, which moved test binaries from
/// `<target>/<profile>/deps/` to `<target>/<profile>/build/<package>/<hash>/out/`;
/// examples are still copied to `<target>/<profile>/examples/`.
fn hello_world() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    let target = exe
        .ancestors()
        .find(|dir| dir.join(".rustc_info.json").is_file() || dir.join("CACHEDIR.TAG").is_file())
        .expect("the test binary is inside a cargo target dir");
    let profile = exe
        .strip_prefix(target)
        .ok()
        .and_then(|rest| rest.components().next())
        .and_then(|dir| dir.as_os_str().to_str())
        .unwrap_or("debug")
        .to_owned();
    let path = target
        .join(&profile)
        .join("examples")
        .join(format!("hello_world{}", std::env::consts::EXE_SUFFIX));
    if !path.is_file() {
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "build",
                "-p",
                "turbomcp",
                "--example",
                "hello_world",
                "--features",
                "client",
            ])
            .arg("--target-dir")
            .arg(target);
        if profile == "release" {
            cargo.arg("--release");
        }
        assert!(
            cargo.status().expect("cargo").success(),
            "building hello_world"
        );
    }
    path
}

fn turbomcp(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .args(args)
        .output()
        .expect("running turbomcp")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "turbomcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("UTF-8 output")
}

fn hello() -> String {
    hello_world().to_string_lossy().into_owned()
}

#[test]
fn tools_are_listed_for_people_and_for_scripts() {
    let human = stdout(&turbomcp(&["tools", &hello()]));
    assert!(human.starts_with("hello"), "{human}");
    assert!(human.contains("Say hello"), "{human}");

    let json: Value =
        serde_json::from_str(&stdout(&turbomcp(&["tools", "--json", &hello()]))).expect("JSON");
    assert_eq!(json[0]["name"], "hello");
    assert_eq!(json[0]["inputSchema"]["required"][0], "name");
}

#[test]
fn a_tool_is_called_with_its_arguments() {
    let out = stdout(&turbomcp(&["call", "hello", "-a", "name=Ada", &hello()]));
    assert_eq!(out.trim(), "Hello, Ada!");
    let out = stdout(&turbomcp(&[
        "call",
        "hello",
        "--args-json",
        r#"{"name": "Bob"}"#,
        "--json",
        &hello(),
    ]));
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["content"][0]["text"], "Hello, Bob!");
}

#[test]
fn a_failed_call_fails_the_command_and_says_why() {
    let output = turbomcp(&["call", "nope", &hello()]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("nope"), "{stderr}");
}

/// The exit status says what kind of failure it was: `2` usage, `3` a
/// server that can't be reached or started, `1` or `4` a server that said
/// no (a tool error, a protocol error).
#[test]
fn the_exit_status_tells_failures_apart() {
    let code = |args: &[&str]| turbomcp(args).status.code();
    assert_eq!(code(&["tools", "/nonexistent/mcp-server"]), Some(3));
    assert_eq!(
        code(&["call", "hello", "--args-json", "[1]", &hello()]),
        Some(2)
    );
    let nope = code(&["call", "nope", &hello()]);
    assert!(matches!(nope, Some(1 | 4)), "{nope:?}");
}

/// Credentials for a command server have nowhere to go: refused, not
/// silently dropped.
#[test]
fn a_bearer_for_a_command_is_refused() {
    let output = turbomcp(&["tools", "--bearer", "t", &hello()]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("environment"), "{stderr}");
}

/// A token exported for HTTP servers doesn't stop a command server from
/// running: `TURBOMCP_BEARER` only goes to a server given by URL.
#[test]
fn a_bearer_in_the_environment_leaves_a_command_alone() {
    let output = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .args(["tools", &hello()])
        .env("TURBOMCP_BEARER", "exported-for-another-server")
        .output()
        .expect("running turbomcp");
    assert!(stdout(&output).contains("hello"));
}

/// Options after a URL are refused, and the refusal repeats neither them
/// (a `--bearer` token, most often) nor the URL (which can carry a key).
#[test]
fn options_after_a_url_are_refused_without_echoing_them() {
    let output = turbomcp(&[
        "tools",
        "https://mcp.example.invalid/mcp?key=url-secret",
        "--bearer",
        "token-secret",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("before the URL"), "{stderr}");
    assert!(!stderr.contains("token-secret"), "{stderr}");
    assert!(!stderr.contains("url-secret"), "{stderr}");
}

/// A token passed as `--header "Authorization: …"` is a usage error that
/// names the options for it, without repeating the token.
#[test]
fn an_authorization_header_points_at_the_bearer_options() {
    let output = turbomcp(&[
        "tools",
        "--header",
        "authorization: Bearer token-secret",
        "https://mcp.example.invalid/mcp",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--bearer"), "{stderr}");
    assert!(!stderr.contains("token-secret"), "{stderr}");
}

#[test]
fn a_probe_reports_every_revision_the_server_speaks() {
    let json: Value =
        serde_json::from_str(&stdout(&turbomcp(&["probe", "--json", &hello()]))).unwrap();
    assert_eq!(json["server"]["name"], "hello");
    assert_eq!(json["negotiated"], "2026-07-28");
    assert_eq!(json["stateful"], false);
    assert_eq!(json["revisions"]["2026-07-28"]["negotiated"], "2026-07-28");
    assert_eq!(json["revisions"]["2025-*"]["negotiated"], "2025-11-25");
    assert_eq!(json["counts"]["tools"], 1);
    assert!(json["capabilities"]["tools"].is_object());
}

/// A ping times one round trip, for people and for scripts. 2026-07-28
/// removed `ping`, so there it times `server/discover`.
#[test]
fn a_ping_reports_its_round_trip_on_every_revision() {
    let out = stdout(&turbomcp(&["ping", &hello()]));
    assert!(
        out.starts_with("pong (") && out.trim_end().ends_with(" ms, server/discover)"),
        "{out}"
    );
    let json: Value = serde_json::from_str(&stdout(&turbomcp(&[
        "ping",
        "--json",
        "--mode",
        "stateful",
        &hello(),
    ])))
    .unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["method"], "ping");
    assert!(json["latencyMs"].is_number(), "{json}");
}

/// A configuration file with `body`, unique to `test`.
fn config(test: &str, body: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("turbomcp-cli-{test}-{}.json", std::process::id()));
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn the_proxy_serves_a_configuration_as_one_server() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "proxy",
        &format!(
            r#"{{"mcpServers": {{
                "left": {{ "command": {hello} }},
                "right": {{ "command": {hello} }},
                "gone": {{ "command": "/nonexistent/server" }},
                "off": {{ "command": "/nonexistent/server", "disabled": true }}
            }}}}"#
        ),
    );
    let me = env!("CARGO_BIN_EXE_turbomcp");
    let config = path.to_string_lossy().into_owned();
    // The CLI's own client, against the CLI's own gateway, over stdio.
    let json: Value = serde_json::from_str(&stdout(&turbomcp(&[
        "tools", "--json", me, "proxy", "--config", &config,
    ])))
    .unwrap();
    let mut names: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["left__hello", "right__hello"]);

    let out = stdout(&turbomcp(&[
        "call",
        "right__hello",
        "-a",
        "name=Cy",
        me,
        "proxy",
        "--config",
        &config,
    ]));
    assert_eq!(out.trim(), "Hello, Cy!");

    // `--strict`: an unreachable server is fatal, not skipped.
    let strict = turbomcp(&["tools", me, "proxy", "--config", &config, "--strict"]);
    assert!(!strict.status.success());
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_configuration_the_proxy_cannot_serve_is_refused_with_a_reason() {
    let path = config(
        "sse",
        r#"{"mcpServers": {"old": {"type": "sse", "url": "https://example.com/sse"}}}"#,
    );
    let output = turbomcp(&["proxy", "--config", &path.to_string_lossy()]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Streamable HTTP"), "{stderr}");
    let _ = std::fs::remove_file(path);
}

/// A gateway a test started. It is killed and reaped when it goes out of
/// scope, so a failed assertion can't leave it running after the test, and
/// its command servers exit with it when their input closes.
struct Gateway(std::process::Child);

impl std::ops::Deref for Gateway {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Gateway {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the gateway `command` serving HTTP on a port the system picks, and
/// the address it got, read back from its log. Finding a free port first and
/// passing it in left a window in which any other process could take it,
/// and then the gateway failed with "address already in use".
fn listening(command: &mut Command) -> (Gateway, std::net::SocketAddr) {
    use std::io::BufRead;
    let mut gateway = Gateway(
        command
            .args(["--http", "127.0.0.1:0"])
            .env("RUST_LOG", "warn,turbomcp_transport_http=info")
            .env("NO_COLOR", "1")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = gateway.stderr.take().unwrap();
    let (found, address) = std::sync::mpsc::channel();
    // Keeps reading after the address, so the gateway never blocks on a
    // full pipe, and passes its log on to the test's output.
    std::thread::spawn(move || {
        let mut found = Some(found);
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            let plain = without_escapes(&line);
            if let Some(addr) = plain
                .split("listening addr=")
                .nth(1)
                .and_then(|addr| addr.trim().parse().ok())
                && let Some(found) = found.take()
            {
                let _ = found.send(addr);
            }
            eprintln!("{line}");
        }
    });
    let addr = address
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the gateway never listened");
    (gateway, addr)
}

/// `line` without terminal color sequences (`ESC [ … m`).
fn without_escapes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A raw HTTP/1.1 exchange with `addr`: the status line and the rest.
fn http(addr: std::net::SocketAddr, request: &str) -> (String, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let (status, rest) = response.split_once("\r\n").unwrap_or((&response, ""));
    (status.to_owned(), rest.to_owned())
}

#[test]
fn the_http_gateway_can_require_bearer_tokens() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "auth",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    let (gateway, addr) = listening(
        Command::new(env!("CARGO_BIN_EXE_turbomcp"))
            .args(["proxy", "--config", &path.to_string_lossy()])
            .args(["--auth-issuer", "https://auth.example.com"])
            .args(["--auth-jwks", "https://auth.example.com/jwks.json"]),
    );

    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let (status, rest) = http(
        addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    assert!(status.contains("401"), "{status}");
    let metadata_url = format!("http://{addr}/.well-known/oauth-protected-resource/mcp");
    assert!(rest.contains(&metadata_url), "{rest}");

    let (status, rest) = http(
        addr,
        &format!(
            "GET /.well-known/oauth-protected-resource/mcp HTTP/1.1\r\nHost: {addr}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    assert!(status.contains("200"), "{status}");
    assert!(rest.contains("https://auth.example.com"), "{rest}");
    assert!(rest.contains(&format!("http://{addr}/mcp")), "{rest}");

    drop(gateway);
    let _ = std::fs::remove_file(path);
}

/// Beyond loopback with nobody checking who calls, every server behind the
/// gateway (commands included) would be anyone's: refused unless asked for.
#[test]
fn an_open_gateway_beyond_loopback_is_refused() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "open",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    // 192.0.2.1 (TEST-NET-1) is no host's address, so binding it fails
    // everywhere: the mistake in the command must be reported first.
    let output = turbomcp(&[
        "proxy",
        "--config",
        &path.to_string_lossy(),
        "--http",
        "192.0.2.1:8080",
    ]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--insecure"), "{stderr}");
    let _ = std::fs::remove_file(path);
}

/// `--path` is the endpoint's literal path. One axum reads as a route
/// pattern (`:x`, `*x`, `{x}`) is refused with a reason before anything is
/// bound, rather than panicking or quietly matching more than it says.
#[test]
fn a_path_that_reads_as_a_pattern_is_refused() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "pattern-path",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    for pattern in ["/mcp/:tenant", "/mcp/*rest", "/mcp/{tenant}"] {
        let output = turbomcp(&[
            "proxy",
            "--config",
            &path.to_string_lossy(),
            "--http",
            "127.0.0.1:0",
            "--path",
            pattern,
        ]);
        assert_eq!(output.status.code(), Some(2), "{pattern}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--path"), "{pattern}: {stderr}");
    }
    let _ = std::fs::remove_file(path);
}

/// `probe` connects once per revision and once more for its report, all
/// with the one token `--bearer-stdin` read.
#[test]
fn a_probe_reads_its_bearer_from_stdin_once() {
    use std::io::Write as _;
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "probe-stdin",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    let (_gateway, addr) = listening(Command::new(env!("CARGO_BIN_EXE_turbomcp")).args([
        "proxy",
        "--config",
        &path.to_string_lossy(),
    ]));
    let mut probe = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .args(["probe", "--json", "--bearer-stdin"])
        .arg(format!("http://{addr}/mcp"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    probe.stdin.take().unwrap().write_all(b"token\n").unwrap();
    let json: Value =
        serde_json::from_str(&stdout(&probe.wait_with_output().unwrap())).expect("JSON");
    assert!(json["negotiated"].is_string(), "{json}");
    let _ = std::fs::remove_file(path);
}

/// `SIGTERM` (what `docker stop` and systemd send) ends the gateway
/// cleanly: it stops serving, shuts its upstreams down, and exits `0`.
#[cfg(unix)]
#[test]
fn the_gateway_shuts_down_on_sigterm() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "sigterm",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    let (mut gateway, _addr) = listening(Command::new(env!("CARGO_BIN_EXE_turbomcp")).args([
        "proxy",
        "--config",
        &path.to_string_lossy(),
    ]));
    let sent = Command::new("kill")
        .args(["-TERM", &gateway.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(status) = gateway.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            panic!("the gateway ignored SIGTERM");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(status.success(), "{status:?}");
    let _ = std::fs::remove_file(path);
}

/// Under `--strict`, one server that can't be reached ends startup, and
/// every server that did connect is shut down cleanly, whichever order they
/// connected in: those after the failing one used to be dropped, their
/// processes killed with no grace. Each marker server writes its marker only
/// once its input closes, so a marker means a clean shutdown.
#[cfg(unix)]
#[test]
fn a_strict_startup_failure_shuts_every_connected_server_down() {
    let dir = std::env::temp_dir().join(format!("turbomcp-strict-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = |name: &str| dir.join(format!("{name}.closed"));
    let server = |name: &str| {
        let script = format!("{} ; touch {}", hello(), marker(name).display());
        serde_json::json!({ "command": "sh", "args": ["-c", script] })
    };
    let body = serde_json::json!({ "mcpServers": {
        "a": server("a"),
        "b": { "command": "/nonexistent/mcp-server" },
        "c": server("c"),
    }});
    let path = config("strict-order", &body.to_string());
    let output = turbomcp(&[
        "proxy",
        "--config",
        &path.to_string_lossy(),
        "--strict",
        "--retry-for",
        "0",
    ]);
    assert!(!output.status.success(), "{output:?}");
    for name in ["a", "c"] {
        assert!(
            marker(name).exists(),
            "`{name}` wasn't shut down cleanly: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_file(path);
}
