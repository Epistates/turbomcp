//! The cross-SDK interop matrix over Streamable HTTP: turbomcp against the
//! official TypeScript (v2), Python and Go SDKs, in both directions and both
//! protocol eras (`2025-11-25` sessions and stateless `2026-07-28`).
//!
//! Each peer under `sdks/` is the smallest real program: a server with one
//! `add` tool that prints `READY <port>`, and a client that connects to a
//! URL, lists the tools, calls `add(2, 3)` and prints a JSON line.
//!
//! Against the TypeScript SDK the matrix also runs the server-to-client
//! paths, where implementations most often disagree: `client_flows.mjs` and
//! `server_flows.mjs` answer an elicitation, report and collect progress, and
//! cancel a running call, against turbomcp's [`Flows`] server and client.
//!
//! A peer whose toolchain (`node`, `uv`, `go`) is missing is skipped with a
//! note, so the suite runs anywhere; CI sets `TURBOMCP_INTEROP_REQUIRE=1`,
//! which turns a skip into a failure.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::OnceCell;
use turbomcp::client::{
    CallOptions, ClientBuilder, ClientResult, ConnectMode, ElicitationHandler, HandlerContext,
    async_trait, connect_http,
};
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;

#[derive(Clone)]
struct Adder;

#[server(name = "turbomcp-adder", version = "1.0.0")]
impl Adder {
    /// Add two integers.
    #[tool]
    async fn add(&self, a: i64, b: i64) -> String {
        (a + b).to_string()
    }
}

/// The server-to-client paths: a tool that elicits, one that reports
/// progress, and one that runs until it is cancelled.
#[derive(Clone, Default)]
struct Flows {
    /// The ids of the `wait` calls that ended by cancellation.
    cancelled: Arc<Mutex<HashSet<String>>>,
}

/// The form `confirm` asks for, on both sides of the matrix.
fn confirm_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "ok": { "type": "boolean" } },
        "required": ["ok"],
    })
}

#[server(name = "turbomcp-flows", version = "1.0.0")]
impl Flows {
    /// Ask the user to confirm.
    #[tool]
    async fn confirm(&self, ctx: &CallToolContext, what: String) -> McpResult<String> {
        let outcome = ctx
            .client
            .elicit(
                "confirm",
                neutral::ElicitParams::new(format!("Confirm {what}?"), confirm_schema()),
            )
            .await?;
        let ok = matches!(outcome.action, neutral::ElicitAction::Accept)
            && outcome.content.get("ok") == Some(&json!(true));
        Ok(if ok {
            format!("confirmed {what}")
        } else {
            format!("declined {what}")
        })
    }

    /// Count, reporting progress.
    #[tool]
    async fn count(&self, ctx: &CallToolContext, to: u32) -> String {
        for i in 1..=to {
            ctx.progress
                .report(f64::from(i), Some(f64::from(to)), None)
                .await;
        }
        format!("counted to {to}")
    }

    /// Wait until cancelled.
    #[tool]
    async fn wait(&self, ctx: &CallToolContext, id: String) -> String {
        // A cancelled handler either sees its token or is dropped, whichever
        // the dispatcher gets to first; the guard records both.
        struct Recorded(Arc<Mutex<HashSet<String>>>, String);
        impl Drop for Recorded {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(std::mem::take(&mut self.1));
            }
        }
        let _recorded = Recorded(Arc::clone(&self.cancelled), id);
        ctx.progress.report(1.0, None, None).await;
        ctx.base.cancellation.cancelled().await;
        "cancelled".into()
    }

    /// Whether `wait` saw its cancellation.
    #[tool]
    async fn was_cancelled(&self, id: String) -> String {
        self.cancelled.lock().unwrap().contains(&id).to_string()
    }
}

/// turbomcp's elicitation handler in the matrix: accepts, and records what
/// it was asked.
#[derive(Clone, Default)]
struct Confirmer(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl ElicitationHandler for Confirmer {
    async fn elicit(
        &self,
        _ctx: &HandlerContext,
        request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        self.0.lock().unwrap().push(request.message);
        let mut content = Map::new();
        content.insert("ok".into(), json!(true));
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            content,
        ))
    }
}

/// One peer SDK: how to run its server and its client.
#[derive(Clone, Copy, Debug)]
enum Sdk {
    TypeScript,
    Python,
    Go,
}

impl Sdk {
    fn dir(self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("sdks")
            .join(match self {
                Self::TypeScript => "ts",
                Self::Python => "python",
                Self::Go => "go",
            })
    }

    fn toolchain(self) -> &'static str {
        match self {
            Self::TypeScript => "node",
            Self::Python => "uv",
            Self::Go => "go",
        }
    }

    /// Whether the peer can run here; installs the TypeScript packages on
    /// first use (the others resolve their own dependencies when run).
    async fn ready(self) -> bool {
        let found = Command::new(self.toolchain())
            // `go` takes `version`, not `--version`.
            .arg(if matches!(self, Self::Go) {
                "version"
            } else {
                "--version"
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success());
        if !found {
            assert!(
                std::env::var_os("TURBOMCP_INTEROP_REQUIRE").is_none(),
                "{self:?}: `{}` is required but missing",
                self.toolchain()
            );
            eprintln!("skipping {self:?}: `{}` not found", self.toolchain());
            return false;
        }
        if matches!(self, Self::TypeScript) {
            if !self.dir().join("node_modules").exists() {
                let has_bun = Command::new("bun")
                    .arg("--version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .is_ok_and(|s| s.success());
                if !has_bun {
                    assert!(
                        std::env::var_os("TURBOMCP_INTEROP_REQUIRE").is_none(),
                        "{self:?}: `bun` is required to install TypeScript dependencies"
                    );
                    eprintln!("skipping {self:?}: `bun` not found");
                    return false;
                }
            }
            // Both TypeScript tests start at once. Without the cell, each sees
            // no `node_modules` and installs into it, and one can run Node
            // while the other is still rewriting the tree.
            static INSTALLED: OnceCell<()> = OnceCell::const_new();
            INSTALLED
                .get_or_init(|| async {
                    if self.dir().join("node_modules").exists() {
                        return;
                    }
                    let status = Command::new("bun")
                        .args([
                            "install",
                            "--frozen-lockfile",
                            "--silent",
                            "--ignore-scripts",
                        ])
                        .current_dir(self.dir())
                        .status()
                        .await
                        .expect("bun runs");
                    assert!(status.success(), "bun install --frozen-lockfile failed");
                })
                .await;
        }
        true
    }

    fn command(self, role: &str) -> Command {
        let mut command = match self {
            Self::TypeScript => {
                let mut c = Command::new("node");
                c.arg(format!("{role}.mjs"));
                c
            }
            Self::Python => {
                let mut c = Command::new("uv");
                c.args(["run", "--locked", "--quiet", &format!("{role}.py")]);
                c
            }
            Self::Go => {
                let mut c = Command::new("go");
                c.args(["run", &format!("./{role}")]);
                c
            }
        };
        command.current_dir(self.dir()).kill_on_drop(true);
        command
    }

    /// Start the peer's server; its URL once it says it is serving.
    async fn serve(self) -> (PeerServer, String) {
        self.serve_as("server").await
    }

    /// Start the peer program `role` as a server; its URL once it says it
    /// is serving.
    async fn serve_as(self, role: &str) -> (PeerServer, String) {
        let mut command = self.command(role);
        // Its own process group: `uv run` and `go run` start the real server
        // as a grandchild, which killing the direct child leaves running
        // (holding the test's stdout open, so the run never ends).
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the peer server starts");
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let port = tokio::time::timeout(Duration::from_secs(120), async {
            while let Some(line) = lines.next_line().await.expect("server stdout") {
                if let Some(port) = line.strip_prefix("READY ") {
                    return port.trim().to_owned();
                }
            }
            panic!("{self:?} server exited before serving");
        })
        .await
        .expect("the peer server comes up");
        // Keep draining its stdout so a chatty server never blocks on it.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        (PeerServer(child), format!("http://127.0.0.1:{port}/mcp"))
    }

    /// Run the peer's client against `url` in `era`; what it printed.
    async fn call(self, url: &str, era: &str) -> Value {
        self.call_as("client", url, era).await
    }

    /// Run the peer program `role` as a client against `url` in `era`; what
    /// it printed.
    async fn call_as(self, role: &str, url: &str, era: &str) -> Value {
        // stderr is captured, not inherited, so a failure carries its own
        // reason instead of leaving it interleaved with the other peers' output.
        let out = tokio::time::timeout(
            Duration::from_secs(120),
            self.command(role).args([url, era]).output(),
        )
        .await
        .expect("the peer client finishes")
        .expect("the peer client runs");
        assert!(
            out.status.success(),
            "{self:?} client failed in the {era} era ({}); its stderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let line = stdout.lines().last().expect("a JSON line");
        serde_json::from_str(line).unwrap_or_else(|e| panic!("{self:?} printed {line:?}: {e}"))
    }
}

/// A running peer server; dropping it ends the server's whole process group.
struct PeerServer(Child);

impl Drop for PeerServer {
    fn drop(&mut self) {
        // A syscall, not `kill(1)`: procps' `kill -KILL -<pgid>` signals the
        // calling process's own group too (and on procps 3.x, not the target
        // at all), which inside a CI step is the runner's.
        #[cfg(unix)]
        if let Some(pid) = self
            .0
            .id()
            .and_then(|pid| rustix::process::Pid::from_raw(pid as i32))
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.0.start_kill();
    }
}

/// Serve [`Adder`] over HTTP on an ephemeral port.
async fn turbomcp_server() -> (String, turbomcp::CancellationToken) {
    serve_turbomcp(Adder).await
}

/// Serve `server` over HTTP on an ephemeral port.
async fn serve_turbomcp<S>(server: S) -> (String, turbomcp::CancellationToken)
where
    S: McpServerCore + Clone + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let shutdown = turbomcp::CancellationToken::new();
    tokio::spawn(server.into_server().serve(
        Http::listener(listener).with_config(HttpConfig::new().with_shutdown(shutdown.clone())),
    ));
    (url, shutdown)
}

/// The peer's client drives turbomcp's server, in both eras.
async fn peer_client_drives_turbomcp(sdk: Sdk) {
    if !sdk.ready().await {
        return;
    }
    let (url, shutdown) = turbomcp_server().await;
    for era in ["legacy", "modern"] {
        let seen = sdk.call(&url, era).await;
        assert_eq!(
            seen,
            json!({ "tools": ["add"], "text": "5", "isError": false }),
            "{sdk:?} client, {era} era"
        );
    }
    shutdown.cancel();
}

/// turbomcp's client drives the peer's server, in both eras.
async fn turbomcp_drives_peer_server(sdk: Sdk) {
    if !sdk.ready().await {
        return;
    }
    let (_child, url) = sdk.serve().await;
    for (mode, era) in [
        (ConnectMode::Stateful, ProtocolVersion::V2025_11_25),
        (ConnectMode::Stateless, ProtocolVersion::V2026_07_28),
    ] {
        let client = connect_http(
            ClientBuilder::new("turbomcp-interop", "1.0.0").with_connect_mode(mode),
            &url,
        )
        .await
        .unwrap_or_else(|e| panic!("{sdk:?} server, {era}: connect: {e}"));
        assert_eq!(client.protocol_version(), &era, "{sdk:?} server");
        let tools = client.list_tools().await.expect("list");
        assert_eq!(tools.tools.len(), 1, "{sdk:?} server, {era}");
        assert_eq!(tools.tools[0].name, "add");
        let mut args = Map::new();
        args.insert("a".into(), json!(2));
        args.insert("b".into(), json!(3));
        let result = client.call_tool("add").arguments(args).await.expect("call");
        assert_eq!(
            result.text_content().as_deref(),
            Some("5"),
            "{sdk:?} server, {era}"
        );
        client.close().await;
    }
}

/// The peer's client answers turbomcp's elicitation, collects its progress
/// and cancels its running call, in both eras.
async fn peer_client_flows(sdk: Sdk) {
    if !sdk.ready().await {
        return;
    }
    let server = Flows::default();
    let (url, shutdown) = serve_turbomcp(server).await;
    for era in ["legacy", "modern"] {
        let seen = sdk.call_as("client_flows", &url, era).await;
        assert_eq!(
            seen,
            json!({
                "asked": ["Confirm the deploy?"],
                "confirmed": "confirmed the deploy",
                "progress": [[1, 3], [2, 3], [3, 3]],
                "counted": "counted to 3",
                "aborted": true,
                "cancelled": true,
            }),
            "{sdk:?} client, {era} era"
        );
    }
    shutdown.cancel();
}

/// turbomcp's client answers the peer server's elicitation, collects its
/// progress and cancels its running call, in both eras.
async fn turbomcp_client_flows(sdk: Sdk) {
    if !sdk.ready().await {
        return;
    }
    let (_child, url) = sdk.serve_as("server_flows").await;
    for (mode, era) in [
        (ConnectMode::Stateful, ProtocolVersion::V2025_11_25),
        (ConnectMode::Stateless, ProtocolVersion::V2026_07_28),
    ] {
        let confirmer = Confirmer::default();
        let client = connect_http(
            ClientBuilder::new("turbomcp-interop", "1.0.0")
                .with_connect_mode(mode)
                .with_elicitation(confirmer.clone()),
            &url,
        )
        .await
        .unwrap_or_else(|e| panic!("{sdk:?} server, {era}: connect: {e}"));
        assert_eq!(client.protocol_version(), &era, "{sdk:?} server");

        let confirmed = client
            .call_tool("confirm")
            .arguments(json!({ "what": "the deploy" }))
            .await
            .expect("confirm");
        assert_eq!(
            confirmed.text_content().as_deref(),
            Some("confirmed the deploy"),
            "{sdk:?} server, {era}"
        );
        assert_eq!(
            *confirmer.0.lock().unwrap(),
            ["Confirm the deploy?"],
            "{sdk:?} server, {era}"
        );

        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        let options = CallOptions::new()
            .on_progress(move |p| sink.lock().unwrap().push((p.progress, p.total)));
        let counted = client
            .call_tool("count")
            .arguments(json!({ "to": 3 }))
            .options(&options)
            .await
            .expect("count");
        assert_eq!(
            counted.text_content().as_deref(),
            Some("counted to 3"),
            "{sdk:?} server, {era}"
        );
        // A report can trail the result it belongs to (they travel as
        // separate messages), so wait for it rather than read once.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while reports.lock().unwrap().len() < 3 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *reports.lock().unwrap(),
            [(1.0, Some(3.0)), (2.0, Some(3.0)), (3.0, Some(3.0))],
            "{sdk:?} server, {era}"
        );

        // Cancel on the first report, which says the call is running.
        let id = format!("turbomcp-{era}");
        let token = turbomcp::CancellationToken::new();
        let on_report = token.clone();
        let options = CallOptions::new()
            .with_cancellation(token)
            .on_progress(move |_| on_report.cancel());
        let ended = client
            .call_tool("wait")
            .arguments(json!({ "id": id }))
            .options(&options)
            .await;
        assert!(ended.is_err(), "{sdk:?} server, {era}: {ended:?}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let seen = client
                .call_tool("was_cancelled")
                .arguments(json!({ "id": id }))
                .await
                .expect("was_cancelled");
            if seen.text_content().as_deref() == Some("true") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{sdk:?} server, {era}: the server never saw the cancellation"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        client.close().await;
    }
}

use turbomcp_core::ProtocolVersion;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typescript_client_drives_turbomcp() {
    peer_client_drives_turbomcp(Sdk::TypeScript).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_drives_typescript_server() {
    turbomcp_drives_peer_server(Sdk::TypeScript).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_client_drives_turbomcp() {
    peer_client_drives_turbomcp(Sdk::Python).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_drives_python_server() {
    turbomcp_drives_peer_server(Sdk::Python).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_client_drives_turbomcp() {
    peer_client_drives_turbomcp(Sdk::Go).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_drives_go_server() {
    turbomcp_drives_peer_server(Sdk::Go).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typescript_client_answers_turbomcp_server() {
    peer_client_flows(Sdk::TypeScript).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_answers_typescript_server() {
    turbomcp_client_flows(Sdk::TypeScript).await;
}
