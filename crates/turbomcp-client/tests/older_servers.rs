//! The client against servers that predate `2025-06-18`: `2025-03-26` and
//! `2024-11-05`. Many servers in use still answer `initialize` with one of
//! them, and the client used to refuse to talk to them at all.
//!
//! Every frame the client sends goes through `CheckedTransport`, which
//! validates it against the negotiated revision's own schema, so "it
//! connected" also means "and said nothing that revision can't read".

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf, split};
use turbomcp_client::{
    ClientBuilder, ClientResult, ConnectMode, ElicitationHandler, HandlerContext, RootsHandler,
    SamplingHandler,
};
use turbomcp_core::ProtocolVersion;
use turbomcp_core::codec::SerdeJsonCodec;
use turbomcp_protocol::neutral;
use turbomcp_service::io::LineTransport;
use turbomcp_wire_check::CheckedTransport;

/// The server end of a duplex pipe, read and written a line at a time.
struct Server {
    lines: Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>,
    out: WriteHalf<tokio::io::DuplexStream>,
}

impl Server {
    fn new(io: tokio::io::DuplexStream) -> Self {
        let (rd, out) = split(io);
        Self {
            lines: BufReader::new(rd).lines(),
            out,
        }
    }

    /// The next frame the client sends.
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("the client sent nothing")
            .unwrap()
            .expect("the client closed the pipe");
        serde_json::from_str(&line).expect("the client sends JSON")
    }

    async fn send(&mut self, frame: Value) {
        self.out
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn answer(&mut self, request: &Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
            .await;
    }

    /// Answer `initialize` on `version` and take the `initialized` that
    /// follows.
    async fn handshake(&mut self, version: &str) {
        let initialize = self.recv().await;
        assert_eq!(initialize["method"], "initialize");
        self.answer(
            &initialize,
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "older", "version": "1.0" }
            }),
        )
        .await;
        assert_eq!(self.recv().await["method"], "notifications/initialized");
    }
}

fn transport(io: tokio::io::DuplexStream) -> impl turbomcp_service::Transport {
    let (rd, wr) = split(io);
    CheckedTransport::new(LineTransport::new(BufReader::new(rd), wr, SerdeJsonCodec).with_batches())
}

struct Sampler {
    audio: bool,
}

#[async_trait]
impl SamplingHandler for Sampler {
    async fn create_message(
        &self,
        _ctx: &HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult> {
        let content = if self.audio {
            neutral::SamplingContent::audio("AAAA", "audio/wav")
        } else {
            neutral::SamplingContent::text("hello")
        };
        Ok(neutral::CreateMessageResult::new("model", vec![content]).with_stop_reason("endTurn"))
    }
}

struct Roots;

#[async_trait]
impl RootsHandler for Roots {
    async fn list_roots(&self, _ctx: &HandlerContext) -> ClientResult<neutral::ListRootsResult> {
        Ok(neutral::ListRootsResult::new(vec![
            neutral::Root::new("file:///work").unwrap(),
        ]))
    }
}

struct Elicit;

#[async_trait]
impl ElicitationHandler for Elicit {
    async fn elicit(
        &self,
        _ctx: &HandlerContext,
        _request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        // Accepts, so an error answer can only come from the revision check.
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            serde_json::Map::new(),
        ))
    }
}

fn client(audio: bool) -> ClientBuilder {
    ClientBuilder::new("older-test", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_sampling(Sampler { audio })
        .with_roots(Roots)
        .with_elicitation(Elicit)
}

const OLDER: [(&str, ProtocolVersion); 2] = [
    ("2025-03-26", ProtocolVersion::V2025_03_26),
    ("2024-11-05", ProtocolVersion::V2024_11_05),
];

/// The client settles on the server's older revision, lists and calls its
/// tools, and declares only what that revision has: no `elicitation`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_connects_to_an_older_server_and_uses_its_tools() {
    for (wire, version) in OLDER {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let script = tokio::spawn(async move {
            let mut server = Server::new(server_io);
            server.handshake(wire).await;
            let list = server.recv().await;
            assert_eq!(list["method"], "tools/list");
            server
                .answer(
                    &list,
                    json!({ "tools": [{
                        "name": "echo",
                        "description": "Echo",
                        "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                    }]}),
                )
                .await;
            let call = server.recv().await;
            assert_eq!(call["method"], "tools/call");
            server
                .answer(
                    &call,
                    json!({ "content": [{ "type": "text", "text": "hi" }], "isError": false }),
                )
                .await;
        });

        let client = client(false)
            .connect(transport(client_io))
            .await
            .unwrap_or_else(|e| panic!("{wire}: {e}"));
        assert_eq!(client.protocol_version(), &version);
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.tools[0].name, "echo");
        let result = client
            .call_tool("echo")
            .arguments(json!({ "text": "hi" }).as_object().unwrap().clone())
            .await
            .unwrap();
        assert_eq!(result.text_content().as_deref(), Some("hi"));
        script.await.unwrap();
    }
}

/// What a server on an older revision asks of the client is answered in
/// that revision's shapes, and elicitation, which it predates, is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_server_is_answered_in_its_own_shapes() {
    for (wire, _) in OLDER {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let script = tokio::spawn(async move {
            let mut server = Server::new(server_io);
            server.handshake(wire).await;
            server
                .send(
                    json!({ "jsonrpc": "2.0", "id": "s1", "method": "sampling/createMessage",
                    "params": { "messages": [{ "role": "user",
                        "content": { "type": "text", "text": "hi" } }], "maxTokens": 10 } }),
                )
                .await;
            let sampled = server.recv().await;
            assert_eq!(sampled["id"], "s1");
            assert_eq!(sampled["result"]["content"]["text"], "hello", "{sampled}");
            server
                .send(json!({ "jsonrpc": "2.0", "id": "s2", "method": "roots/list" }))
                .await;
            let roots = server.recv().await;
            assert_eq!(roots["result"]["roots"][0]["uri"], "file:///work");
            server
                .send(json!({ "jsonrpc": "2.0", "id": "s3", "method": "elicitation/create",
                    "params": { "message": "?", "requestedSchema": { "type": "object", "properties": {} } } }))
                .await;
            let refused = server.recv().await;
            assert!(refused.get("error").is_some(), "{refused}");
        });
        let client = client(false)
            .connect(transport(client_io))
            .await
            .unwrap_or_else(|e| panic!("{wire}: {e}"));
        tokio::time::timeout(Duration::from_secs(10), script)
            .await
            .expect("the script finished")
            .unwrap();
        drop(client);
    }
}

/// `2024-11-05` has no audio, so a sampling answer carrying some is refused
/// rather than sent in a shape the server can't read. `2025-03-26` has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_reaches_a_2025_03_26_server_but_not_a_2024_11_05_one() {
    for (wire, carried) in [("2025-03-26", true), ("2024-11-05", false)] {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let script = tokio::spawn(async move {
            let mut server = Server::new(server_io);
            server.handshake(wire).await;
            server
                .send(
                    json!({ "jsonrpc": "2.0", "id": 7, "method": "sampling/createMessage",
                    "params": { "messages": [{ "role": "user",
                        "content": { "type": "text", "text": "hi" } }], "maxTokens": 10 } }),
                )
                .await;
            server.recv().await
        });
        let client = client(true)
            .connect(transport(client_io))
            .await
            .unwrap_or_else(|e| panic!("{wire}: {e}"));
        let answer = tokio::time::timeout(Duration::from_secs(10), script)
            .await
            .expect("the script finished")
            .unwrap();
        if carried {
            assert_eq!(
                answer["result"]["content"]["type"], "audio",
                "{wire}: {answer}"
            );
        } else {
            assert!(answer.get("error").is_some(), "{wire}: {answer}");
        }
        drop(client);
    }
}

/// "MCP implementations ... MUST support receiving JSON-RPC batches"
/// (`2025-03-26`): each member of a batch is taken as if it came alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_from_a_2025_03_26_server_is_taken_apart() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let script = tokio::spawn(async move {
        let mut server = Server::new(server_io);
        server.handshake("2025-03-26").await;
        server
            .send(json!([
                { "jsonrpc": "2.0", "method": "notifications/tools/list_changed" },
                { "jsonrpc": "2.0", "id": "p1", "method": "ping" },
                { "jsonrpc": "2.0", "id": "r1", "method": "roots/list" }
            ]))
            .await;
        let mut answered = vec![
            server.recv().await["id"].clone(),
            server.recv().await["id"].clone(),
        ];
        answered.sort_by_key(ToString::to_string);
        assert_eq!(answered, vec![json!("p1"), json!("r1")]);
    });
    let client = client(false)
        .connect(transport(client_io))
        .await
        .expect("connect");
    tokio::time::timeout(Duration::from_secs(10), script)
        .await
        .expect("the script finished")
        .unwrap();
    drop(client);
}

/// A malformed response fails only the matching call, while a bad server
/// request gets its own reply and a valid sibling completes the other call.
#[tokio::test]
async fn mixed_batch_settles_each_outstanding_request_once() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let script = tokio::spawn(async move {
        let mut server = Server::new(server_io);
        server.handshake("2025-03-26").await;
        let mut a = server.recv().await;
        let mut b = server.recv().await;
        if a["method"] != "tools/list" {
            std::mem::swap(&mut a, &mut b);
        }
        assert_eq!(a["method"], "tools/list");
        assert_eq!(b["method"], "tools/call");
        let batch = json!([
            {"jsonrpc": "2.0", "id": a["id"], "error": false},
            {"jsonrpc": "2.0", "id": "bad", "method": "roots/list", "params": "wrong"},
            {
                "jsonrpc": "2.0",
                "id": b["id"],
                "result": {"content": [{"type": "text", "text": "ok"}]}
            }
        ]);
        server.send(batch).await;
        let error = server.recv().await;
        assert_eq!(error["id"], "bad");
        assert_eq!(error["error"]["code"], -32600);
    });
    let client = client(false).connect(transport(client_io)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (list, call) = tokio::join!(
            client.list_tools(),
            client.call_tool("echo").arguments(json!({}))
        );
        assert!(matches!(list, Err(turbomcp_client::ClientError::Decode(_))));
        assert_eq!(call.unwrap().text_content().as_deref(), Some("ok"));
        script.await.unwrap();
    })
    .await
    .expect("a malformed response must not hold a pending request");
}
