//! Cross-SDK interop between turbomcp and the official Rust MCP SDK (`rmcp`),
//! both directions, on all three revisions, in-process over a duplex pipe.
//!
//! Both SDKs frame newline-delimited JSON over an `AsyncRead + AsyncWrite`
//! stream, so a `tokio::io::duplex` connects them directly with no subprocess.
//!
//! ## Why test each revision
//!
//! This suite used to run only on `2025-11-25`, because that was rmcp's latest.
//! rmcp 3.x added `2026-07-28`, and the two revisions do not share a lifecycle:
//! the legacy one is a stateful `initialize` + `notifications/initialized`
//! handshake, the frozen one is a stateless `server/discover` with per-request
//! `_meta`. Testing only the legacy path left the newer wire — the one with
//! fewer implementations to disagree with, and so the more likely to drift —
//! covered by nothing but our own tests on both ends.

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, GetPromptRequestParams, Implementation,
    ProtocolVersion, ReadResourceRequestParams, ServerCapabilities, ServerConfig,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
use rmcp::{
    ErrorData as RmcpError, ServerHandler, ServiceExt, object, schemars, tool, tool_handler,
    tool_router,
};

use tokio::io::{BufReader, split};
use turbomcp::client::{ClientBuilder, ConnectMode};
use turbomcp::prelude::*;
use turbomcp::{Json, LegacySessionAdapter, SerdeJsonCodec, serve};
use turbomcp_service::io::LineTransport;

// ---- an rmcp server with one `add` tool ------------------------------------

#[derive(Clone)]
struct RmcpAdder {
    // Read by the `#[tool_handler]`-generated code, not visible to dead-code analysis.
    #[allow(dead_code)]
    tool_router: ToolRouter<RmcpAdder>,
    /// What this server advertises, so one type covers all three revisions.
    protocol_version: ProtocolVersion,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct AddArgs {
    a: i32,
    b: i32,
}

#[tool_router]
impl RmcpAdder {
    fn new(protocol_version: ProtocolVersion) -> Self {
        Self {
            tool_router: Self::tool_router(),
            protocol_version,
        }
    }

    #[tool(description = "Add two integers")]
    fn add(
        &self,
        Parameters(AddArgs { a, b }): Parameters<AddArgs>,
    ) -> Result<CallToolResult, RmcpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text(
            (a + b).to_string(),
        )]))
    }

    #[tool(description = "Return a tool-level error")]
    fn fail(&self) -> Result<CallToolResult, RmcpError> {
        Ok(CallToolResult::error(vec![ContentBlock::text(
            "rmcp intentional error",
        )]))
    }
}

#[tool_handler]
impl ServerHandler for RmcpAdder {
    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        std::borrow::Cow::Owned(vec![self.protocol_version.clone()])
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::from_build_env())
            .with_protocol_version(self.protocol_version.clone())
    }
}

// ---- a turbomcp server with tools, resources, prompts, structured output ---

#[derive(serde::Serialize, turbomcp::schemars::JsonSchema)]
struct InteropStats {
    count: u64,
    sum: i64,
}

#[derive(Clone)]
struct TurboAdder;

#[server(name = "turbo-adder", version = "1.0.0")]
impl TurboAdder {
    /// Add two integers.
    #[tool(description = "Add two integers")]
    async fn add(&self, a: i64, b: i64) -> McpResult<String> {
        Ok((a + b).to_string())
    }

    /// Always return a tool-level error (`isError: true`).
    #[tool(description = "Return a tool-level error")]
    async fn fail(&self) -> McpResult<String> {
        Err(McpError::tool_execution_failed(
            "fail",
            "turbomcp intentional error",
        ))
    }

    /// Return structured JSON output with an `outputSchema`.
    #[tool(description = "Return structured statistics")]
    async fn stats(&self, count: u64, sum: i64) -> Json<InteropStats> {
        Json(InteropStats { count, sum })
    }

    /// Static text resource for cross-SDK `resources/list` + `resources/read`.
    #[resource("note://hello", mime_type = "text/plain")]
    async fn hello_note(&self) -> McpResult<String> {
        Ok("hello from turbomcp resource".to_string())
    }

    /// Parameterized prompt for cross-SDK `prompts/list` + `prompts/get`.
    #[prompt(description = "Greet a user by name")]
    async fn greet(&self, name: String) -> String {
        format!("Welcome, {name}!")
    }
}

/// Pull the first text block out of an rmcp `CallToolResult` via its JSON form
/// (robust against accessor-API churn).
fn rmcp_text(result: &CallToolResult) -> String {
    let v = serde_json::to_value(result).expect("serialize rmcp result");
    v["content"][0]["text"]
        .as_str()
        .expect("text content")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_drives_rmcp_server() {
    drive_stateful_rmcp(ProtocolVersion::V_2025_11_25).await;
}

#[tokio::test]
async fn turbomcp_negotiates_june_2025_with_rmcp() {
    drive_stateful_rmcp(ProtocolVersion::V_2025_06_18).await;
}

async fn drive_stateful_rmcp(version: ProtocolVersion) {
    let expected = version.to_string();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);

    // rmcp server on one end.
    let (s_rd, s_wr) = split(server_io);
    let server = tokio::spawn(async move {
        let running = RmcpAdder::new(version).serve((s_rd, s_wr)).await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    // turbomcp client on the other end (legacy = rmcp's protocol version).
    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = ClientBuilder::new("turbomcp-client", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(transport)
        .await
        .expect("turbomcp handshakes with rmcp server");

    assert_eq!(client.protocol_version().as_str(), expected);
    // The handshake negotiated against the real SDK and surfaced its identity.
    assert!(
        client.server_info().is_some(),
        "rmcp advertised server info"
    );

    let tools = client.list_tools().await.expect("list_tools");
    assert!(tools.tools.iter().any(|t| t.name == "add"));

    let mut args = serde_json::Map::new();
    args.insert("a".into(), serde_json::json!(2));
    args.insert("b".into(), serde_json::json!(3));
    let result = client
        .call_tool("add")
        .arguments(args)
        .await
        .expect("call_tool");
    assert!(matches!(&result.content[0], neutral::Content::Text { text, .. } if text == "5"));

    let err_result = client
        .call_tool("fail")
        .arguments(serde_json::Map::new())
        .await
        .expect("tool error decodes as isError CallToolResult");
    assert!(err_result.is_error, "rmcp tool error sets isError");
    assert_eq!(
        err_result.text_content().as_deref(),
        Some("rmcp intentional error")
    );

    drop(client); // closes the pipe; the rmcp server's `waiting()` returns.
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_drives_turbomcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);

    // turbomcp dual-stack server on one end (rmcp speaks the legacy path).
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let service = LegacySessionAdapter::new(TurboAdder.into_server().build());
    let server = tokio::spawn(serve(transport, service));

    // rmcp client on the other end (`()` is the no-op client handler).
    let client = ().serve(client_io).await.expect("rmcp handshakes with turbomcp server");
    assert_eq!(
        client.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2025_11_25
    );

    let tools = client.list_all_tools().await.expect("list_all_tools");
    assert!(tools.iter().any(|t| t.name == "add"));

    let result = client
        .call_tool(CallToolRequestParams::new("add").with_arguments(object!({ "a": 2, "b": 3 })))
        .await
        .expect("rmcp call_tool against turbomcp");
    assert_eq!(rmcp_text(&result), "5");

    // Tool-level error (`isError: true`).
    let fail = client
        .call_tool(CallToolRequestParams::new("fail"))
        .await
        .expect("rmcp call_tool fail against turbomcp");
    assert_eq!(fail.is_error, Some(true));

    // Structured output (`structuredContent`).
    let stats = client
        .call_tool(
            CallToolRequestParams::new("stats").with_arguments(object!({ "count": 4, "sum": 10 })),
        )
        .await
        .expect("rmcp call_tool stats against turbomcp");
    assert_eq!(
        stats.structured_content,
        Some(serde_json::json!({ "count": 4, "sum": 10 }))
    );

    // Resources (`list` + `read`).
    let resources = client
        .list_all_resources()
        .await
        .expect("rmcp list_all_resources");
    assert!(resources.iter().any(|r| r.uri == "note://hello"));
    let read = client
        .read_resource(ReadResourceRequestParams::new("note://hello"))
        .await
        .expect("rmcp read_resource");
    let read_json = serde_json::to_value(&read).expect("serialize read_resource");
    assert_eq!(
        read_json["contents"][0]["text"].as_str(),
        Some("hello from turbomcp resource")
    );

    // Prompts (`list` + `get`).
    let prompts = client
        .list_all_prompts()
        .await
        .expect("rmcp list_all_prompts");
    assert!(prompts.iter().any(|p| p.name == "greet"));
    let prompt = client
        .get_prompt(
            GetPromptRequestParams::new("greet").with_arguments(object!({ "name": "Rust" })),
        )
        .await
        .expect("rmcp get_prompt");
    let prompt_json = serde_json::to_value(&prompt).expect("serialize get_prompt");
    assert_eq!(
        prompt_json["messages"][0]["content"]["text"].as_str(),
        Some("Welcome, Rust!")
    );

    client.cancel().await.expect("rmcp shutdown");
    drain(server).await;
}

// ---- the same two directions on the frozen 2026-07-28 revision -------------
//
// Not a copy of the pair above with a constant changed: the revisions differ in
// lifecycle, so each side has to be driven a different way. turbomcp selects it
// with `ConnectMode::Stateless`, rmcp with `ClientLifecycleMode::Discover`, and
// both replace the stateful handshake with a single `server/discover`.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_drives_rmcp_server_on_2026_07_28() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);

    let (s_rd, s_wr) = split(server_io);
    let server = tokio::spawn(async move {
        let running = RmcpAdder::new(ProtocolVersion::V_2026_07_28)
            .serve((s_rd, s_wr))
            .await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = ClientBuilder::new("turbomcp-client", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .connect(transport)
        .await
        .expect("turbomcp discovers an rmcp server on 2026-07-28");

    assert_eq!(
        client.protocol_version().as_str(),
        "2026-07-28",
        "the stateless path was actually negotiated, not a legacy fallback"
    );

    let tools = client.list_tools().await.expect("list_tools");
    assert!(tools.tools.iter().any(|t| t.name == "add"));

    let mut args = serde_json::Map::new();
    args.insert("a".into(), serde_json::json!(2));
    args.insert("b".into(), serde_json::json!(3));
    let result = client
        .call_tool("add")
        .arguments(args)
        .await
        .expect("call_tool");
    assert!(matches!(&result.content[0], neutral::Content::Text { text, .. } if text == "5"));

    drop(client);
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_drives_turbomcp_server_on_2026_07_28() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);

    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let service = LegacySessionAdapter::new(TurboAdder.into_server().build());
    let server = tokio::spawn(serve(transport, service));

    // `Discover` rather than `Auto`, so a regression that made our server refuse
    // `server/discover` fails here instead of silently passing on the legacy path.
    let client = ()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("rmcp discovers a turbomcp server on 2026-07-28");

    let tools = client.list_all_tools().await.expect("list_all_tools");
    assert!(tools.iter().any(|t| t.name == "add"));

    let result = client
        .call_tool(CallToolRequestParams::new("add").with_arguments(object!({ "a": 2, "b": 3 })))
        .await
        .expect("rmcp call_tool against turbomcp on 2026-07-28");
    assert_eq!(rmcp_text(&result), "5");

    let stats = client
        .call_tool(
            CallToolRequestParams::new("stats").with_arguments(object!({ "count": 2, "sum": 9 })),
        )
        .await
        .expect("rmcp call_tool stats on 2026-07-28");
    assert_eq!(
        stats.structured_content,
        Some(serde_json::json!({ "count": 2, "sum": 9 }))
    );

    let read = client
        .read_resource(ReadResourceRequestParams::new("note://hello"))
        .await
        .expect("rmcp read_resource on 2026-07-28");
    let read_json = serde_json::to_value(&read).expect("serialize read_resource");
    assert_eq!(
        read_json["contents"][0]["text"].as_str(),
        Some("hello from turbomcp resource")
    );

    let prompt = client
        .get_prompt(
            GetPromptRequestParams::new("greet").with_arguments(object!({ "name": "2026" })),
        )
        .await
        .expect("rmcp get_prompt on 2026-07-28");
    let prompt_json = serde_json::to_value(&prompt).expect("serialize get_prompt");
    assert_eq!(
        prompt_json["messages"][0]["content"]["text"].as_str(),
        Some("Welcome, 2026!")
    );

    client.cancel().await.expect("rmcp shutdown");
    drain(server).await;
}

// ---- Streamable HTTP interop, both directions ------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_http_client_drives_rmcp_http_server() {
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

    for (version, mode) in [
        (ProtocolVersion::V_2025_11_25, ConnectMode::Stateful),
        (ProtocolVersion::V_2026_07_28, ConnectMode::Stateless),
    ] {
        let server_version = version.clone();
        let service = StreamableHttpService::new(
            move || Ok(RmcpAdder::new(server_version.clone())),
            std::sync::Arc::new(LocalSessionManager::default()),
            {
                let mut config = StreamableHttpServerConfig::default();
                config.json_response = true;
                config.legacy_session_mode = matches!(mode, ConnectMode::Stateful);
                config
            },
        );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let app = axum::Router::new().nest_service("/mcp", service);
            let _ = axum::serve(listener, app).await;
        });

        let client = turbomcp::client::connect_http(
            ClientBuilder::new("turbomcp-http-interop", "1.0.0").with_connect_mode(mode),
            &format!("http://{addr}/mcp"),
        )
        .await
        .expect("turbomcp HTTP connects to rmcp HTTP server");
        assert_eq!(client.protocol_version().as_str(), version.to_string());

        let mut args = serde_json::Map::new();
        args.insert("a".into(), serde_json::json!(7));
        args.insert("b".into(), serde_json::json!(8));
        let result = client
            .call_tool("add")
            .arguments(args)
            .await
            .expect("HTTP call_tool");
        assert_eq!(result.text_content().as_deref(), Some("15"));

        client.close().await;
        server.abort();
        assert!(
            server
                .await
                .expect_err("server stopped before teardown")
                .is_cancelled()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_http_client_drives_turbomcp_http_server() {
    use rmcp::transport::StreamableHttpClientTransport;
    use turbomcp::http::{Http, HttpConfig};

    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = turbomcp::CancellationToken::new();
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    let server = tokio::spawn(
        TurboAdder
            .into_server()
            .serve(Http::listener(listener).with_config(config)),
    );

    let url = format!("http://{addr}/mcp");

    // 2025-11-25 stateful over HTTP.
    let legacy =
        ().serve(StreamableHttpClientTransport::from_uri(url.clone()))
            .await
            .expect("rmcp HTTP handshake (2025-11-25)");
    let r = legacy
        .call_tool(CallToolRequestParams::new("add").with_arguments(object!({ "a": 10, "b": 20 })))
        .await
        .expect("rmcp HTTP add (2025-11-25)");
    assert_eq!(rmcp_text(&r), "30");
    legacy.cancel().await.expect("rmcp HTTP shutdown");

    // 2026-07-28 stateless over HTTP.
    let modern = ()
        .serve_with_lifecycle(
            StreamableHttpClientTransport::from_uri(url),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("rmcp HTTP discover (2026-07-28)");
    let r = modern
        .call_tool(CallToolRequestParams::new("add").with_arguments(object!({ "a": 11, "b": 22 })))
        .await
        .expect("rmcp HTTP add (2026-07-28)");
    assert_eq!(rmcp_text(&r), "33");
    modern.cancel().await.expect("rmcp HTTP shutdown");

    shutdown.cancel();
    drain(server).await;
}

#[derive(Clone)]
struct JuneServer;

#[server(name = "june-only", version = "1", protocols("2025-06-18"))]
impl JuneServer {
    /// Echo the input.
    #[tool]
    async fn echo(&self, value: String) -> String {
        value
    }
}

#[tokio::test]
async fn rmcp_negotiates_june_2025_with_turbomcp() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = split(server_io);
    let server = tokio::spawn(serve(
        LineTransport::new(BufReader::new(read), write, SerdeJsonCodec),
        LegacySessionAdapter::new(JuneServer.into_server().build()),
    ));
    let client = ().serve(client_io).await.unwrap();
    assert_eq!(
        client.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2025_06_18
    );
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools[0].name, "echo");
    let response = client
        .call_tool(CallToolRequestParams::new("echo").with_arguments(object!({ "value": "June" })))
        .await
        .unwrap();
    assert_eq!(rmcp_text(&response), "June");
    client.cancel().await.unwrap();
    drain(server).await;
}

async fn drain<E: std::fmt::Debug>(server: tokio::task::JoinHandle<Result<(), E>>) {
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("server drain timeout")
        .expect("server task failed")
        .expect("server shutdown failed");
}
