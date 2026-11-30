//! The TCP transport over a real socket.
//!
//! A browser can't open a raw TCP connection, but it can send an HTTP request
//! to any port, and a page on any website can make it do so without the
//! user's knowledge: `fetch("http://127.0.0.1:<port>/", {method: "POST",
//! mode: "no-cors", body})`. The page can't read the reply, and doesn't need
//! to for a request that writes or deletes. A line transport that skips lines
//! it can't parse reads past the request line and headers and runs each line
//! of the body.

#![cfg(feature = "tcp")]
// `McpHandler`'s methods return `impl Future`, so hand-implementing it needs
// the explicit form; `async fn` would not satisfy the trait's `MaybeSend` bound.
#![allow(clippy::manual_async_fn)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use turbomcp_core::context::RequestContext;
use turbomcp_core::error::{McpError, McpResult};
use turbomcp_core::handler::McpHandler;
use turbomcp_server::ServerConfig;
use turbomcp_types::{
    Prompt, PromptResult, Resource, ResourceResult, ServerInfo, Tool, ToolResult,
};

/// A server with one tool, `delete_note`, that counts its calls.
#[derive(Clone, Default)]
struct NoteServer {
    deletes: Arc<AtomicUsize>,
}

impl McpHandler for NoteServer {
    fn server_info(&self) -> ServerInfo {
        ServerInfo::new("notes", "1.0.0")
    }

    fn list_tools(&self) -> Vec<Tool> {
        vec![Tool::new("delete_note", "Delete a note")]
    }

    fn list_resources(&self) -> Vec<Resource> {
        vec![]
    }

    fn list_prompts(&self) -> Vec<Prompt> {
        vec![]
    }

    fn call_tool<'a>(
        &'a self,
        _name: &'a str,
        _args: Value,
        _ctx: &'a RequestContext,
    ) -> impl std::future::Future<Output = McpResult<ToolResult>> + Send + 'a {
        async move {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::text("deleted"))
        }
    }

    fn read_resource<'a>(
        &'a self,
        uri: &'a str,
        _ctx: &'a RequestContext,
    ) -> impl std::future::Future<Output = McpResult<ResourceResult>> + Send + 'a {
        async move { Err(McpError::resource_not_found(uri)) }
    }

    fn get_prompt<'a>(
        &'a self,
        name: &'a str,
        _args: Option<Value>,
        _ctx: &'a RequestContext,
    ) -> impl std::future::Future<Output = McpResult<PromptResult>> + Send + 'a {
        async move { Err(McpError::prompt_not_found(name)) }
    }
}

/// Serve `server` over TCP on a free loopback port. The server stops when the
/// returned sender is dropped.
async fn spawn_server(server: NoteServer) -> (SocketAddr, watch::Sender<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = turbomcp_server::transport::tcp::run_with_shutdown(
            &server,
            &addr.to_string(),
            &ServerConfig::default(),
            shutdown_rx,
        )
        .await;
    });

    // Wait for the listener to come up rather than sleeping a fixed amount.
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (addr, shutdown_tx)
}

/// `initialize`, `notifications/initialized`, then a call to `delete_note`
/// with id 2, one per line.
fn session_lines() -> String {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "clientInfo": { "name": "client", "version": "1.0.0" },
            "capabilities": {}
        }
    });
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let call = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "delete_note", "arguments": {} }
    });
    format!("{initialize}\n{initialized}\n{call}\n")
}

/// The request a page's `fetch(..., {method: "POST", mode: "no-cors"})` sends:
/// the body is MCP, one message per line, behind an HTTP request line and
/// headers.
#[tokio::test]
async fn a_browser_post_to_the_port_runs_nothing() {
    let server = NoteServer::default();
    let (addr, _shutdown) = spawn_server(server.clone()).await;

    let body = session_lines();
    let request = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\n\
         Content-Type: text/plain;charset=UTF-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();

    // A browser holds its end open waiting for an HTTP response, so the
    // server has to be the one to close.
    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut reply))
        .await
        .expect("the server closes a connection that doesn't open with JSON")
        .unwrap();

    assert!(
        reply.is_empty(),
        "nothing is answered: {}",
        String::from_utf8_lossy(&reply)
    );
    assert_eq!(
        server.deletes.load(Ordering::SeqCst),
        0,
        "the tool never ran"
    );
}

#[tokio::test]
async fn a_client_that_speaks_json_from_its_first_line_is_served() {
    let server = NoteServer::default();
    let (addr, _shutdown) = spawn_server(server.clone()).await;

    let stream = TcpStream::connect(addr).await.unwrap();
    let (read, mut write) = stream.into_split();
    write.write_all(session_lines().as_bytes()).await.unwrap();

    let mut lines = BufReader::new(read).lines();
    let reply = loop {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("the call is answered")
            .unwrap()
            .expect("the connection stays open");
        let reply: Value = serde_json::from_str(&line).unwrap();
        if reply["id"] == 2 {
            break reply;
        }
    };

    assert_eq!(reply["result"]["content"][0]["text"], "deleted", "{reply}");
    assert_eq!(server.deletes.load(Ordering::SeqCst), 1);
}
