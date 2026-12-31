//! `2026-07-28` rules the happy path never exercises, each against a scripted
//! server: an unrecognized `resultType` on any result, an `input_required`
//! where no input can be asked for, a multi-round `resources/read` kept out
//! of the response cache, and a server request that belongs to no call. And
//! on `2025-11-25`, a server request that reuses an id still in flight.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use turbomcp_wire_check::CheckedTransport;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split};
use turbomcp_client::{Client, ClientBuilder, ClientError, ElicitationHandler, SamplingHandler};
use turbomcp_core::codec::SerdeJsonCodec;
use turbomcp_protocol::neutral;
use turbomcp_service::io::LineTransport;

/// Frames the client sent that were not requests or notifications: its
/// answers to the server's own requests.
type Answers = Arc<Mutex<Vec<Value>>>;

/// A scripted server writing raw frames, so a reply can be a server request
/// as well as a response. `2026-07-28` discovery is answered here.
async fn connect<F>(builder: ClientBuilder, mut frames_for: F) -> (Client, Answers)
where
    F: FnMut(&str, &Value) -> Vec<Value> + Send + 'static,
{
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let answers = Answers::default();
    let seen = Arc::clone(&answers);
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).expect("client sends valid json");
            let Some(method) = frame.get("method").and_then(Value::as_str) else {
                seen.lock().unwrap().push(frame);
                continue;
            };
            let out = match method {
                "server/discover" => vec![result_for(
                    &frame,
                    json!({
                        "capabilities": { "tools": {}, "resources": {} },
                        "supportedVersions": ["2026-07-28"],
                        "resultType": "complete", "cacheScope": "private", "ttlMs": 0
                    }),
                )],
                other => frames_for(other, &frame),
            };
            for out in out {
                wr.write_all(format!("{out}\n").as_bytes()).await.unwrap();
            }
        }
    });
    let (rd, wr) = split(client_io);
    let client = builder
        .connect(CheckedTransport::new(LineTransport::new(
            BufReader::new(rd),
            wr,
            SerdeJsonCodec,
        )))
        .await
        .expect("handshake");
    (client, answers)
}

fn result_for(frame: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": frame.get("id").cloned().unwrap_or(Value::Null), "result": result })
}

struct Accept;

#[async_trait]
impl ElicitationHandler for Accept {
    async fn elicit(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
        _request: neutral::ElicitParams,
    ) -> turbomcp_client::ClientResult<neutral::ElicitOutcome> {
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            Map::new(),
        ))
    }
}

/// Counts the sampling requests it is asked to run.
#[derive(Clone, Default)]
struct CountingSampler(Arc<AtomicUsize>);

#[async_trait]
impl SamplingHandler for CountingSampler {
    async fn create_message(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
        _request: neutral::CreateMessageParams,
    ) -> turbomcp_client::ClientResult<neutral::CreateMessageResult> {
        self.0.fetch_add(1, SeqCst);
        Err(ClientError::Protocol("not in this test".into()))
    }
}

/// "A `resultType` of any value unrecognized by the client MUST be considered
/// invalid" — on a list result as much as on a call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrecognized_result_type_is_invalid_on_any_result() {
    let (client, _) = connect(ClientBuilder::new("edges", "1.0.0"), |method, frame| {
        match method {
            "tools/list" => vec![result_for(
                frame,
                json!({ "tools": [], "resultType": "streaming", "cacheScope": "private", "ttlMs": 0 }),
            )],
            other => panic!("unexpected method {other}"),
        }
    })
    .await;
    let err = client.list_tools().await.expect_err("invalid result");
    assert!(matches!(err, ClientError::Protocol(_)), "{err:?}");
}

/// A `resultType` that isn't a string is unrecognized, not absent: absent
/// would read the result as complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_type_that_isnt_a_string_is_invalid() {
    let (client, _) = connect(
        ClientBuilder::new("edges", "1.0.0"),
        |method, frame| match method {
            "tools/list" => vec![result_for(
                frame,
                json!({ "tools": [], "resultType": 7, "cacheScope": "private", "ttlMs": 0 }),
            )],
            other => panic!("unexpected method {other}"),
        },
    )
    .await;
    let err = client.list_tools().await.expect_err("invalid result");
    assert!(matches!(err, ClientError::Protocol(_)), "{err:?}");
}

/// Only `tools/call`, `resources/read` and `prompts/get` can ask for input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_required_is_invalid_where_no_input_can_be_asked() {
    let (client, _) = connect(
        ClientBuilder::new("edges", "1.0.0"),
        |method, frame| match method {
            "tools/list" => vec![result_for(
                frame,
                json!({ "resultType": "input_required", "requestState": "x" }),
            )],
            other => panic!("unexpected method {other}"),
        },
    )
    .await;
    let err = client.list_tools().await.expect_err("invalid result");
    assert!(matches!(err, ClientError::Protocol(_)), "{err:?}");
}

/// "Results from requests that include `inputResponses` or `requestState`
/// MUST NOT be cached": the next read of the same URI asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_that_asked_for_input_is_not_cached() {
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let (client, _) = connect(
        ClientBuilder::new("edges", "1.0.0")
            .with_response_cache(true)
            .with_elicitation(Accept),
        move |method, frame| match method {
            "resources/read" => {
                counted.fetch_add(1, SeqCst);
                let answered = frame["params"].get("inputResponses").is_some();
                if answered {
                    vec![result_for(
                        frame,
                        json!({
                            "contents": [{ "uri": "vault://pin", "text": "secret" }],
                            "resultType": "complete", "cacheScope": "private", "ttlMs": 60000
                        }),
                    )]
                } else {
                    vec![result_for(
                        frame,
                        json!({
                            "resultType": "input_required",
                            "inputRequests": { "pin": {
                                "method": "elicitation/create",
                                "params": {
                                    "mode": "form", "message": "PIN?",
                                    "requestedSchema": { "type": "object", "properties": {} }
                                }
                            }}
                        }),
                    )]
                }
            }
            other => panic!("unexpected method {other}"),
        },
    )
    .await;
    for _ in 0..2 {
        let read = client.read_resource("vault://pin").await.expect("read");
        assert_eq!(read.contents.len(), 1);
    }
    assert_eq!(
        reads.load(SeqCst),
        4,
        "both reads asked, and both were answered"
    );
}

/// `2026-07-28` removed all server-to-client requests (including `ping` and
/// `sampling/createMessage`): on stdio/WS the client refuses them with
/// `-32601` (`METHOD_NOT_FOUND`), and the handler never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unassociated_server_request_is_refused() {
    let sampler = CountingSampler::default();
    let runs = Arc::clone(&sampler.0);
    let (client, answers) = connect(
        ClientBuilder::new("edges", "1.0.0").with_sampling(sampler),
        |method, frame| match method {
            "tools/list" => vec![
                json!({
                    "jsonrpc": "2.0", "id": "srv-1", "method": "sampling/createMessage",
                    "params": { "messages": [], "maxTokens": 1 }
                }),
                result_for(
                    frame,
                    json!({ "tools": [], "resultType": "complete", "cacheScope": "private", "ttlMs": 0 }),
                ),
            ],
            other => panic!("unexpected method {other}"),
        },
    )
    .await;
    client.list_tools().await.expect("list");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let answer = loop {
        if let Some(answer) = answers.lock().unwrap().first().cloned() {
            break answer;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client answered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    assert_eq!(answer["id"], "srv-1");
    assert_eq!(answer["error"]["code"], -32601);
    assert_eq!(runs.load(SeqCst), 0, "the sampling handler never ran");
}

/// A `tools/list` whose second tool has no `inputSchema`.
fn one_bad_tool(method: &str, frame: &Value) -> Vec<Value> {
    assert_eq!(method, "tools/list");
    vec![result_for(
        frame,
        json!({
            "tools": [
                { "name": "good", "inputSchema": { "type": "object" } },
                { "name": "broken" },
                { "name": "fine", "inputSchema": { "type": "object" } }
            ],
            "resultType": "complete", "cacheScope": "private", "ttlMs": 0
        }),
    )]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_malformed_list_item_fails_the_list_by_default_and_names_it() {
    let (client, _) = connect(ClientBuilder::new("strict", "1"), one_bad_tool).await;
    let Err(ClientError::Decode(why)) = client.list_tools().await else {
        panic!("a malformed tool decoded");
    };
    assert!(why.starts_with("tools[1]"), "{why}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lenient_lists_leave_out_only_the_item_that_does_not_decode() {
    let builder = ClientBuilder::new("lenient", "1").with_lenient_lists(true);
    let (client, _) = connect(builder, one_bad_tool).await;
    let tools = client.list_tools().await.expect("the rest of the list");
    let names: Vec<&str> = tools.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["good", "fine"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lenient_lists_still_fail_a_result_whose_fault_is_no_items() {
    let builder = ClientBuilder::new("lenient", "1").with_lenient_lists(true);
    let (client, _) = connect(builder, |_, frame| {
        vec![result_for(
            frame,
            json!({ "tools": "not a list", "resultType": "complete" }),
        )]
    })
    .await;
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::Decode(_))
    ));
}

/// Holds every elicitation until released, counting the ones it starts.
#[derive(Clone)]
struct Held {
    started: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl ElicitationHandler for Held {
    async fn elicit(
        &self,
        _ctx: &turbomcp_client::HandlerContext,
        _request: neutral::ElicitParams,
    ) -> turbomcp_client::ClientResult<neutral::ElicitOutcome> {
        self.started.fetch_add(1, SeqCst);
        let _ = self.release.acquire().await;
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            Map::new(),
        ))
    }
}

/// A server that sends a second request with the id of one still in flight
/// gets one answer for that id, not two: a second answer, an error, would be
/// taken as the answer to the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reused_in_flight_server_request_id_is_answered_once() {
    let held = Held {
        started: Arc::default(),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (started, release) = (Arc::clone(&held.started), Arc::clone(&held.release));
    let elicit = json!({
        "jsonrpc": "2.0", "id": "dup", "method": "elicitation/create",
        "params": { "message": "Who?", "requestedSchema": { "type": "object", "properties": {} } }
    });
    let (_client, answers) = connect(
        ClientBuilder::new("edges", "1.0.0")
            .with_connect_mode(turbomcp_client::ConnectMode::Stateful)
            .with_elicitation(held),
        move |method, frame| match method {
            "initialize" => vec![result_for(
                frame,
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "serverInfo": { "name": "dup", "version": "1.0.0" }
                }),
            )],
            "notifications/initialized" => vec![elicit.clone(), elicit.clone()],
            _ => Vec::new(),
        },
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while started.load(SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the first never ran"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // Time for the second to arrive while the first is held.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    release.add_permits(2);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while answers.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never answered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let answers = answers.lock().unwrap().clone();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["id"], "dup");
    assert_eq!(answers[0]["result"]["action"], "accept", "{answers:?}");
    assert_eq!(
        started.load(SeqCst),
        1,
        "the reused id ran a second handler"
    );
}

/// A `ping` that reuses the id of a request still in flight is a reused id
/// like any other: answering it, even with `{}`, gives the id two answers,
/// and the server could take the ping's for the elicitation's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ping_that_reuses_an_in_flight_id_is_not_answered() {
    let held = Held {
        started: Arc::default(),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    };
    let (started, release) = (Arc::clone(&held.started), Arc::clone(&held.release));
    let elicit = json!({
        "jsonrpc": "2.0", "id": "dup", "method": "elicitation/create",
        "params": { "message": "Who?", "requestedSchema": { "type": "object", "properties": {} } }
    });
    let ping = json!({ "jsonrpc": "2.0", "id": "dup", "method": "ping" });
    let (_client, answers) = connect(
        ClientBuilder::new("edges", "1.0.0")
            .with_connect_mode(turbomcp_client::ConnectMode::Stateful)
            .with_elicitation(held),
        move |method, frame| match method {
            "initialize" => vec![result_for(
                frame,
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "serverInfo": { "name": "dup", "version": "1.0.0" }
                }),
            )],
            "notifications/initialized" => vec![elicit.clone(), ping.clone()],
            _ => Vec::new(),
        },
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while started.load(SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the elicitation never ran"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    release.add_permits(1);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while answers.lock().unwrap().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never answered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let answers = answers.lock().unwrap().clone();
    assert_eq!(answers.len(), 1, "{answers:?}");
    assert_eq!(answers[0]["result"]["action"], "accept", "{answers:?}");
}

/// Answers `tools/call` with a result whose middle block is an image
/// without its `mimeType`, between two good text blocks.
fn one_bad_block(method: &str, frame: &Value) -> Vec<Value> {
    let result = match method {
        "tools/list" => json!({ "tools": [], "resultType": "complete" }),
        "tools/call" => json!({
            "content": [
                { "type": "text", "text": "before" },
                { "type": "image", "data": "aGk=" },
                { "type": "text", "text": "after" }
            ],
            "resultType": "complete"
        }),
        other => panic!("unexpected {other}"),
    };
    vec![result_for(frame, result)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_malformed_content_block_fails_the_call_by_default() {
    let (client, _) = connect(ClientBuilder::new("strict", "1"), one_bad_block).await;
    assert!(matches!(
        client.call_tool("shot").arguments(Map::new()).await,
        Err(ClientError::Decode(_))
    ));
}

/// A gateway relays tools that work from hosts that don't check their
/// results: lenient, a block that doesn't decode costs that block, not the
/// call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lenient_tool_results_leave_out_only_the_block_that_does_not_decode() {
    let builder = ClientBuilder::new("lenient", "1").with_lenient_tool_results(true);
    let (client, _) = connect(builder, one_bad_block).await;
    let result = client
        .call_tool("shot")
        .arguments(Map::new())
        .await
        .expect("the rest of the result");
    let texts: Vec<String> = result
        .content
        .iter()
        .filter_map(|block| match block {
            neutral::Content::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["before", "after"]);
    assert_eq!(result.content.len(), 2);
}
