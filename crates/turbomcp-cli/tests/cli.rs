//! The `turbomcp` binary end to end, against the facade's examples run over
//! stdio, and against itself serving a configuration.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

/// The facade's example `name`, built if this run didn't build it.
///
/// The target dir is the nearest ancestor of this test binary holding cargo's
/// `.rustc_info.json` or its `CACHEDIR.TAG` (cargo writes the tag only when it
/// creates the directory itself). Counting levels up from the binary stopped
/// working in Rust 1.100, which moved test binaries from
/// `<target>/<profile>/deps/` to `<target>/<profile>/build/<package>/<hash>/out/`;
/// examples are still copied to `<target>/<profile>/examples/`.
fn example(name: &str) -> PathBuf {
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
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if !path.is_file() {
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "build",
                "-p",
                "turbomcp",
                "--example",
                name,
                "--features",
                "client",
            ])
            .arg("--target-dir")
            .arg(target);
        if profile == "release" {
            cargo.arg("--release");
        }
        assert!(cargo.status().expect("cargo").success(), "building {name}");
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

/// The `hello_world` example: one tool.
fn hello() -> String {
    example("hello_world").to_string_lossy().into_owned()
}

/// The `resources_prompts` example: two resources and two prompts, no tools.
fn docs() -> String {
    example("resources_prompts").to_string_lossy().into_owned()
}

/// The `structured_output` example: one tool with structured output.
fn analyzer() -> String {
    example("structured_output").to_string_lossy().into_owned()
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

/// `--env` gives a command server a variable `--inherit-env` doesn't pass;
/// without it, a server that needs one fails, and the error says how to
/// give it.
#[cfg(unix)]
#[test]
fn env_gives_a_command_server_what_it_needs() {
    let hello = hello();
    let server = [
        "sh",
        "-c",
        r#"[ "$SERVER_TOKEN" = s3cret ] && exec "$0""#,
        &hello,
    ];
    let mut args = vec!["tools", "--timeout", "10", "--env", "SERVER_TOKEN"];
    args.extend(server);
    let given = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .args(&args)
        .env("SERVER_TOKEN", "s3cret")
        .output()
        .expect("running turbomcp");
    assert!(stdout(&given).contains("hello"));

    let mut args = vec!["tools", "--timeout", "10"];
    args.extend(server);
    let missing = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .args(&args)
        .env("SERVER_TOKEN", "s3cret")
        .output()
        .expect("running turbomcp");
    assert_eq!(missing.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("\nhint: ") && stderr.contains("--env KEY"),
        "{stderr}"
    );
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

/// An option this command doesn't know, before the server, is refused by
/// name. It used to be taken for the command to run, which failed as a
/// server that couldn't start.
#[test]
fn an_unknown_option_is_refused_by_name() {
    let output = turbomcp(&["tools", "--no-such-option", &hello()]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--no-such-option"), "{stderr}");
    assert!(!stderr.contains("could not start"), "{stderr}");
    // A command's own flags still pass through to it.
    let listed = stdout(&turbomcp(&["tools", "--json", &hello(), "--unused-flag"]));
    assert!(listed.contains("hello"), "{listed}");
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

/// The probe's report for people names the server, each revision it
/// speaks, what it declares and how much it offers.
#[test]
fn a_probe_reads_for_people() {
    let out = stdout(&turbomcp(&["probe", &docs()]));
    let line = |label: &str| {
        out.lines()
            .find(|l| l.trim_start().starts_with(label))
            .unwrap_or_else(|| panic!("no `{label}` line in:\n{out}"))
            .to_owned()
    };
    assert!(line("server").ends_with("docs 1.0.0"), "{out}");
    assert!(
        line("negotiated").ends_with("2026-07-28 (stateless)"),
        "{out}"
    );
    assert!(line("2026-07-28").ends_with("yes: 2026-07-28"), "{out}");
    assert!(line("2025-*").ends_with("yes: 2025-11-25"), "{out}");
    assert!(line("capabilities").contains("resources"), "{out}");
    assert!(line("capabilities").contains("prompts"), "{out}");
    assert!(!line("capabilities").contains("tools"), "{out}");
    assert!(
        line("offers").ends_with("2 resources, 0 templates, 2 prompts"),
        "{out}"
    );
}

/// Resources are listed by URI with their description, and as the
/// protocol's JSON with the templates alongside.
#[test]
fn resources_are_listed_for_people_and_for_scripts() {
    let human = stdout(&turbomcp(&["resources", &docs()]));
    let config = human
        .lines()
        .find(|l| l.starts_with("config://app"))
        .unwrap_or_else(|| panic!("{human}"));
    assert!(
        config.ends_with("The application's (static) configuration, as JSON."),
        "{human}"
    );
    assert!(
        human.lines().any(|l| l.starts_with("docs://readme")),
        "{human}"
    );

    let json: Value =
        serde_json::from_str(&stdout(&turbomcp(&["resources", "--json", &docs()]))).unwrap();
    let mut uris: Vec<&str> = json["resources"]
        .as_array()
        .expect("a resources array")
        .iter()
        .map(|r| r["uri"].as_str().expect("a URI"))
        .collect();
    uris.sort_unstable();
    assert_eq!(uris, ["config://app", "docs://readme"]);
    assert_eq!(json["resourceTemplates"], Value::Array(Vec::new()));
}

/// Prompts are listed with their arguments, and as the protocol's JSON.
#[test]
fn prompts_are_listed_with_their_arguments() {
    let human = stdout(&turbomcp(&["prompts", &docs()]));
    assert!(
        human
            .lines()
            .any(|l| l.starts_with("translate text target_language")),
        "{human}"
    );
    assert!(
        human.lines().any(|l| l.starts_with("summarize text")),
        "{human}"
    );

    let json: Value =
        serde_json::from_str(&stdout(&turbomcp(&["prompts", "--json", &docs()]))).unwrap();
    let translate = json
        .as_array()
        .expect("a prompts array")
        .iter()
        .find(|p| p["name"] == "translate")
        .expect("the translate prompt");
    assert_eq!(translate["arguments"][0]["name"], "text");
    assert_eq!(translate["arguments"][0]["required"], true);
    assert_eq!(translate["arguments"][1]["name"], "target_language");
}

/// A server that offers none of a kind lists nothing, and the command
/// still succeeds.
#[test]
fn what_a_server_does_not_offer_lists_as_nothing() {
    assert_eq!(stdout(&turbomcp(&["tools", &docs()])), "");
    assert_eq!(stdout(&turbomcp(&["resources", &hello()])), "");
    assert_eq!(stdout(&turbomcp(&["prompts", &hello()])), "");
    let json: Value =
        serde_json::from_str(&stdout(&turbomcp(&["tools", "--json", &docs()]))).unwrap();
    assert_eq!(json, Value::Array(Vec::new()));
}

/// A resource reads as its text, or as the protocol's JSON; one the server
/// doesn't have is the server's error.
#[test]
fn a_resource_is_read() {
    let out = stdout(&turbomcp(&["read", "config://app", &docs()]));
    assert_eq!(
        out.trim(),
        r#"{"name":"docs","debug":false,"max_items":100}"#
    );

    let json: Value = serde_json::from_str(&stdout(&turbomcp(&[
        "read",
        "docs://readme",
        "--json",
        &docs(),
    ])))
    .unwrap();
    assert_eq!(json["contents"][0]["uri"], "docs://readme");
    assert!(
        json["contents"][0]["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("# Docs server")),
        "{json}"
    );

    let missing = turbomcp(&["read", "docs://missing", &docs()]);
    assert_eq!(missing.status.code(), Some(4));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("reading docs://missing"), "{stderr}");
}

/// A prompt renders each message as `role: content`, with the arguments
/// given as `key=value`.
#[test]
fn a_prompt_is_rendered_with_its_arguments() {
    let out = stdout(&turbomcp(&[
        "prompt",
        "translate",
        "-a",
        "text=Bonjour",
        "-a",
        "target_language=English",
        &docs(),
    ]));
    assert!(
        out.starts_with("user: Translate the following text into English."),
        "{out}"
    );
    assert!(out.trim_end().ends_with("Bonjour"), "{out}");

    let json: Value = serde_json::from_str(&stdout(&turbomcp(&[
        "prompt",
        "summarize",
        "--arg",
        "text=a long story",
        "--json",
        &docs(),
    ])))
    .unwrap();
    assert_eq!(json["messages"][0]["role"], "user");
    assert!(
        json["messages"][0]["content"]["text"]
            .as_str()
            .is_some_and(|t| t.ends_with("a long story")),
        "{json}"
    );

    let unpaired = turbomcp(&["prompt", "summarize", "-a", "text", &docs()]);
    assert_eq!(unpaired.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&unpaired.stderr);
    assert!(stderr.contains("key=value"), "{stderr}");
}

/// A tool's structured output is printed after its content; `--arg` parses
/// a value as JSON and `--arg-str` keeps it a string.
#[test]
fn structured_output_is_printed_after_the_content() {
    let out = stdout(&turbomcp(&[
        "call",
        "analyze",
        "-a",
        "numbers=[4, 6]",
        &analyzer(),
    ]));
    let structured = out
        .find("{\n")
        .map(|at| &out[at..])
        .unwrap_or_else(|| panic!("no pretty-printed structured output in:\n{out}"));
    let stats: Value = serde_json::from_str(structured).expect("structured output");
    assert_eq!(stats["count"], 2);
    assert_eq!(stats["mean"], 5.0);

    let as_string = turbomcp(&[
        "call",
        "analyze",
        "--arg-str",
        "numbers=[4, 6]",
        &analyzer(),
    ]);
    assert!(!as_string.status.success());

    let empty = turbomcp(&[
        "call",
        "analyze",
        "--args-json",
        r#"{"numbers": []}"#,
        &analyzer(),
    ]);
    assert_eq!(empty.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&empty.stdout);
    assert!(stdout.contains("numbers must be non-empty"), "{stdout}");

    for malformed in [
        &["call", "analyze", "-a", "numbers", analyzer().as_str()][..],
        &[
            "call",
            "analyze",
            "--arg-str",
            "numbers",
            analyzer().as_str(),
        ][..],
        &["call", "analyze", "--args-json", "{", analyzer().as_str()][..],
    ] {
        assert_eq!(turbomcp(malformed).status.code(), Some(2), "{malformed:?}");
    }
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

/// A gateway a test started. It is stopped and reaped when it goes out of
/// scope, so a failed assertion can't leave it running after the test, and
/// its command servers exit with it when their input closes.
struct Gateway(std::process::Child);

impl Gateway {
    /// Send it `SIGTERM`, as an operator stopping it would, and wait up to
    /// `within` for it to exit: its status, or `None` if it was still running.
    #[cfg(unix)]
    fn terminate(&mut self, within: std::time::Duration) -> Option<std::process::ExitStatus> {
        // Checked first: once reaped, its pid may belong to another process.
        if let Ok(Some(status)) = self.0.try_wait() {
            return Some(status);
        }
        let sent = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()
            .is_ok_and(|status| status.success());
        let deadline = std::time::Instant::now() + within;
        while sent && std::time::Instant::now() < deadline {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }
}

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
    /// Stopped the way an operator stops it, so it exits through its own
    /// shutdown (and an instrumented build writes its coverage, which a kill
    /// would lose), and killed if that takes too long.
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.terminate(std::time::Duration::from_secs(10)).is_some() {
            return;
        }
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

/// A front door the gateway couldn't serve safely or correctly is refused
/// with a reason before anything binds or starts: a relative `--path`,
/// keys fetched over plain HTTP from another host, an audience that isn't
/// an absolute URL, or every address with no audience to put in tokens.
/// So is a server that exchanges callers' tokens when nobody checks them.
#[test]
fn a_front_door_the_gateway_cannot_serve_is_refused() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "front-door",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    let config = path.to_string_lossy().into_owned();
    let auth = [
        "--auth-issuer",
        "https://auth.example.com",
        "--auth-jwks",
        "https://auth.example.com/jwks.json",
    ];
    let cases: [(&[&str], &str); 5] = [
        (
            &["--http", "127.0.0.1:0", "--path", "mcp"],
            "must start with `/`",
        ),
        (
            &[
                "--http",
                "127.0.0.1:0",
                "--auth-issuer",
                "https://auth.example.com",
                "--auth-jwks",
                "http://auth.example.com/jwks.json",
            ],
            "plain HTTP",
        ),
        (
            &[
                &["--http", "127.0.0.1:0", "--auth-audience", "not a url"][..],
                &auth[..],
            ]
            .concat(),
            "not a valid URL",
        ),
        (
            &[
                &["--http", "127.0.0.1:0", "--auth-audience", "/mcp"][..],
                &auth[..],
            ]
            .concat(),
            "absolute URL",
        ),
        (
            &[&["--http", "0.0.0.0:0"][..], &auth[..]].concat(),
            "give it with --auth-audience",
        ),
    ];
    for (args, reason) in cases {
        let output = turbomcp(&[&["proxy", "--config", config.as_str()][..], args].concat());
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(reason), "{args:?}: {stderr}");
    }

    let exchanging = self::config(
        "front-door-exchange",
        r#"{"mcpServers": {"remote": {
            "url": "https://mcp.example.invalid/mcp",
            "turbomcp": {"auth": {"tokenExchange": {
                "issuer": "https://auth.example.com",
                "clientId": "gateway",
                "clientSecret": "secret"
            }}}
        }}}"#,
    );
    let output = turbomcp(&["proxy", "--config", &exchanging.to_string_lossy()]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--auth-issuer"), "{stderr}");
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(exchanging);
}

/// Keys fetched over plain HTTP are fine from this machine: nobody else is
/// on that path.
#[test]
fn keys_over_plain_http_from_loopback_are_accepted() {
    let hello = serde_json::to_string(&hello()).unwrap();
    let path = config(
        "loopback-jwks",
        &format!(r#"{{"mcpServers": {{"hi": {{"command": {hello}}}}}}}"#),
    );
    for jwks in [
        "http://localhost:9/jwks.json",
        "http://[::1]:9/jwks.json",
        "http://127.0.0.1:9/jwks.json",
    ] {
        let (gateway, addr) = listening(
            Command::new(env!("CARGO_BIN_EXE_turbomcp"))
                .args(["proxy", "--config", &path.to_string_lossy()])
                .args(["--auth-issuer", "https://auth.example.com"])
                .args(["--auth-jwks", jwks])
                .args(["--auth-scopes", "mcp:use"]),
        );
        let (status, _) = http(
            addr,
            &format!(
                "GET /.well-known/oauth-protected-resource/mcp HTTP/1.1\r\nHost: {addr}\r\n\
                 Connection: close\r\n\r\n"
            ),
        );
        assert!(status.contains("200"), "{jwks}: {status}");
        drop(gateway);
    }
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
    let status = gateway
        .terminate(std::time::Duration::from_secs(20))
        .expect("the gateway ignored SIGTERM");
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

/// An endpoint on loopback that answers every request `status`, until the
/// test ends.
fn answering(status: &'static str) -> std::net::SocketAddr {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                // The request's head, then as much body as it declares.
                let mut seen = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                    if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let head = String::from_utf8_lossy(&seen[..head_end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while seen.len() < head_end + length {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            });
        }
    });
    addr
}

/// A server that refuses the gateway for want of credentials says so at
/// once: waiting won't bring them. It used to be retried for the whole
/// `--retry-for` and then reported as unreachable.
#[test]
fn a_server_that_needs_credentials_says_so_at_once() {
    for status in ["401 Unauthorized", "403 Forbidden"] {
        let addr = answering(status);
        let body = serde_json::json!({ "mcpServers": {
            "locked": { "url": format!("http://{addr}/mcp") },
        }});
        let path = config(&format!("locked-{}", &status[..3]), &body.to_string());
        let started = std::time::Instant::now();
        let output = turbomcp(&[
            "proxy",
            "--config",
            &path.to_string_lossy(),
            "--strict",
            "--retry-for",
            "20",
        ]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{status}: {stderr}");
        assert!(
            stderr.contains("needs credentials") && stderr.contains(&status[..3]),
            "{status}: {stderr}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{status}: retried for {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_file(path);
    }
}

/// Ctrl-C during an operation stops its command server too, even one that
/// ignores the signal and would outlive its closed stdin: the server is in
/// a process group of its own, which the signal never reaches, and the
/// signal used to end `turbomcp` without stopping it.
#[cfg(unix)]
#[test]
fn ctrl_c_stops_the_command_server_too() {
    use std::time::{Duration, Instant};
    let alive = |pid: &str| {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let dir = std::env::temp_dir().join(format!("turbomcp-sigint-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pidfile = dir.join("server.pid");
    // A server that never answers and ignores the polite signals.
    let script = format!(
        "echo $$ > {}; trap '' INT TERM; exec sleep 1000",
        pidfile.display()
    );
    let mut gateway = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .args(["tools", "sh", "-c", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("running turbomcp");
    let started = Instant::now();
    let server = loop {
        if let Ok(pid) = std::fs::read_to_string(&pidfile)
            && !pid.trim().is_empty()
        {
            break pid.trim().to_owned();
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the server never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    Command::new("kill")
        .args(["-INT", &gateway.id().to_string()])
        .status()
        .unwrap();
    let status = loop {
        if let Some(status) = gateway.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(20) {
            let _ = gateway.kill();
            panic!("turbomcp ignored Ctrl-C");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Reaped by whoever adopted it, so give it a moment to go.
    let stopped = Instant::now();
    while alive(&server) && stopped.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let survived = alive(&server);
    if survived {
        let _ = Command::new("kill").args(["-KILL", &server]).status();
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!survived, "the command server outlived Ctrl-C");
    assert_eq!(status.code(), Some(130), "{status:?}");
}

/// A command named without its extension starts as Windows' own shell
/// would start it, through `PATHEXT`: `npx` in a host's configuration is
/// `npx.cmd`, which used to be reported as not found.
#[cfg(windows)]
#[test]
fn a_cmd_shim_starts_by_its_bare_name() {
    let dir = std::env::temp_dir().join(format!("turbomcp-shim-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("hello-shim.cmd"),
        format!("@\"{}\" %*\r\n", hello()),
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(dir.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .env("PATH", &path)
        .args(["tools", "hello-shim"])
        .output()
        .expect("running turbomcp");
    let _ = std::fs::remove_dir_all(&dir);
    let listed = stdout(&output);
    assert!(listed.contains("hello"), "{listed}");
}

/// Relative `envFile` in `--config` resolves against the config file's parent
/// directory even when `turbomcp` is invoked from a completely different CWD.
#[cfg(unix)]
#[test]
fn relative_env_file_resolves_against_config_directory_not_cwd() {
    let dir = std::env::temp_dir().join(format!("turbomcp-cli-relenv-{}", std::process::id()));
    let cfg_dir = dir.join("config_dir");
    let other_dir = dir.join("other_cwd");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    std::fs::write(cfg_dir.join(".env"), "SERVER_TOKEN=from-config-dir\n").unwrap();
    let hello = hello();
    let cfg = cfg_dir.join("servers.json");
    std::fs::write(
        &cfg,
        serde_json::json!({
            "mcpServers": {
                "checked": {
                    "command": "sh",
                    "args": ["-c", r#"[ "$SERVER_TOKEN" = from-config-dir ] && exec "$0""#, hello],
                    "envFile": ".env"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_turbomcp"))
        .current_dir(&other_dir)
        .args([
            "tools",
            "--config",
            &cfg.to_string_lossy(),
            "--server",
            "checked",
        ])
        .output()
        .expect("running turbomcp");
    let _ = std::fs::remove_dir_all(&dir);
    let listed = stdout(&output);
    assert!(listed.contains("hello"), "{listed}");
}

/// `--preflight` fails fast at startup when two mounted servers collide on a
/// resource URI (resources are never prefixed by mounting).
#[test]
fn proxy_preflight_fails_fast_on_resource_collision() {
    let dir = std::env::temp_dir().join(format!("turbomcp-cli-preflight-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let docs = docs();
    let cfg = dir.join("servers.json");
    std::fs::write(
        &cfg,
        serde_json::json!({
            "mcpServers": {
                "a": { "command": docs },
                "b": { "command": docs }
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = turbomcp(&[
        "proxy",
        "--config",
        &cfg.to_string_lossy(),
        "--retry-for",
        "0",
        "--preflight",
    ]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("preflight"), "{stderr}");
}

/// `--network-policy public-only` refuses a loopback HTTP upstream on
/// `turbomcp proxy`.
#[test]
fn proxy_network_policy_public_only_refuses_loopback_upstream() {
    let dir = std::env::temp_dir().join(format!("turbomcp-cli-netpol-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("servers.json");
    std::fs::write(
        &cfg,
        serde_json::json!({
            "mcpServers": {
                "local": { "url": "http://127.0.0.1:9/mcp" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = turbomcp(&[
        "proxy",
        "--config",
        &cfg.to_string_lossy(),
        "--strict",
        "--retry-for",
        "0",
        "--network-policy",
        "public-only",
    ]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
}
