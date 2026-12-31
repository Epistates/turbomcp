//! Unix domain socket Streamable HTTP round-trip tests (client + server + peer
//! credentials + `0600` permissions + stale-socket guard).

#![cfg(all(unix, feature = "http-server", feature = "http-client"))]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use turbomcp_core::{Extensions, Implementation, JsonRpcMessage, JsonRpcRequest, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, Server, VersionDispatcher,
    WithTools,
};
use turbomcp_service::{CancellationToken, NetworkFacts, Serve, Transport};
use turbomcp_transport_http::{Http, HttpClientConfig, HttpConfig, UnixPeerCredentials};

#[derive(Clone, Default)]
struct CredEcho {
    seen_cred: Arc<Mutex<Option<UnixPeerCredentials>>>,
    seen_network: Arc<Mutex<Option<NetworkFacts>>>,
}

impl McpServerCore for CredEcho {
    fn server_info(&self) -> Implementation {
        Implementation::new("uds-echo", "0.1.0")
    }
}

impl WithTools for CredEcho {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "whoami_unix",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        let cred = ctx.base.extensions.get::<UnixPeerCredentials>().copied();
        let net = ctx.base.extensions.get::<NetworkFacts>().cloned();
        *self.seen_cred.lock() = cred;
        *self.seen_network.lock() = net;
        let text = match cred {
            Some(c) => format!("uid={} gid={}", c.uid, c.gid),
            None => "no-cred".to_owned(),
        };
        Ok(neutral::CallToolResult::text(text))
    }
}

fn temp_socket_path(name: &str) -> PathBuf {
    // Keep socket paths short so they always fit within macOS `SUN_LEN` (104 bytes).
    let id = uuid::Uuid::new_v4().simple().to_string();
    PathBuf::from(format!(
        "/tmp/tmcp-{name}-{}-{}.sock",
        std::process::id(),
        &id[..8]
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_socket_round_trip_permissions_and_peer_credentials() {
    let path = temp_socket_path("rt");
    let echo = CredEcho::default();
    let seen_cred = Arc::clone(&echo.seen_cred);
    let seen_network = Arc::clone(&echo.seen_network);

    let shutdown = CancellationToken::new();
    let server = Server::new(VersionDispatcher::new(
        echo,
        MethodRouter::new().with_tools(),
    ));
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    let serve_path = path.clone();
    let serving = tokio::spawn(Http::bind_unix(serve_path, config).serve(server));

    // Wait for socket file creation (or surface bind error immediately).
    tokio::time::timeout(Duration::from_secs(3), async {
        while !path.exists() {
            assert!(
                !serving.is_finished(),
                "server task exited before creating unix socket"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unix socket should be created");

    // Verify 0600 default permissions.
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "unix socket must default to 0600 permissions");

    let mut transport = HttpClientConfig::unix_socket(&path).build().unwrap();
    let caps = transport.capabilities();
    assert_eq!(
        caps.network.as_ref().map(|n| n.transport),
        Some("unix"),
        "client transport capabilities should report unix transport"
    );

    // Send a 2026-07-28 tools/call over UDS.
    let call = JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({
            "name": "whoami_unix",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            }
        })),
    );
    transport
        .send_with(JsonRpcMessage::Request(call), Extensions::new())
        .await
        .unwrap();
    let (reply, _) = tokio::time::timeout(Duration::from_secs(5), transport.recv_with())
        .await
        .expect("reply should arrive over UDS")
        .unwrap()
        .expect("frame present");
    let JsonRpcMessage::Response(resp) = reply else {
        panic!("expected response, got {reply:?}");
    };
    assert!(resp.error.is_none(), "unexpected error: {:?}", resp.error);
    let result: Value = resp.result.unwrap();
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("uid="),
        "unexpected result: {result}"
    );

    // Also verify direct requester works over UDS.
    let direct = transport.direct_requester();
    let call2 = JsonRpcRequest::new(
        2,
        "tools/call",
        Some(json!({
            "name": "whoami_unix",
            "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            }
        })),
    );
    let (resp2, _) = direct
        .send_request(&call2, &Extensions::new())
        .await
        .unwrap();
    assert!(resp2.error.is_none(), "{resp2:?}");

    // Verify peer credentials and NetworkFacts were extracted by the server.
    let cred = seen_cred
        .lock()
        .expect("UnixPeerCredentials must be attached");
    let net = seen_network
        .lock()
        .clone()
        .expect("NetworkFacts must be attached");
    assert_eq!(net.transport, "unix");
    assert_eq!(net.protocol_name, Some("http"));
    assert!(
        net.peer_address
            .as_deref()
            .is_some_and(|p| p.starts_with(&format!("unix:uid={}:gid={}", cred.uid, cred.gid))),
        "unexpected NetworkFacts: {net:?}"
    );

    transport.close().await.unwrap();
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .expect("server should shut down")
        .unwrap()
        .unwrap();
    assert!(!path.exists(), "socket file should be unlinked on shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bind_unix_replaces_stale_socket_but_refuses_live_socket_and_regular_files() {
    // 1. Refuse clobbering a regular file.
    let regular = temp_socket_path("reg");
    std::fs::write(&regular, b"do not delete").unwrap();
    let err = Http::bind_unix(&regular, HttpConfig::new())
        .serve(Server::new(VersionDispatcher::new(
            CredEcho::default(),
            MethodRouter::new().with_tools(),
        )))
        .await
        .expect_err("must refuse replacing a regular file");
    assert!(regular.exists(), "regular file must not be unlinked");
    assert!(err.to_string().contains("non-socket"), "{err}");
    let _ = std::fs::remove_file(&regular);

    // 2. Clean up a stale socket left behind after a listener drops without unlink.
    let stale = temp_socket_path("stale");
    {
        let _listener = std::os::unix::net::UnixListener::bind(&stale).unwrap();
        // Drop listener without removing the file → stale socket on disk.
    }
    assert!(stale.exists());
    let shutdown = CancellationToken::new();
    let serve_stale = stale.clone();
    let serving = tokio::spawn(
        Http::bind_unix(
            serve_stale,
            HttpConfig::new().with_shutdown(shutdown.clone()),
        )
        .serve(Server::new(VersionDispatcher::new(
            CredEcho::default(),
            MethodRouter::new().with_tools(),
        ))),
    );
    // Wait until the new listener is actively accepting connections on `stale`.
    tokio::time::timeout(Duration::from_secs(3), async {
        while std::os::unix::net::UnixStream::connect(&stale).is_err() {
            assert!(
                !serving.is_finished(),
                "server task exited before binding stale unix socket"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server should rebind stale socket");

    // 3. A second bind on the same live socket must fail with AddrInUse.
    let live_err = Http::bind_unix(&stale, HttpConfig::new())
        .serve(Server::new(VersionDispatcher::new(
            CredEcho::default(),
            MethodRouter::new().with_tools(),
        )))
        .await
        .expect_err("must refuse binding over a live socket");
    assert!(
        live_err.to_string().contains("already in use"),
        "{live_err}"
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
