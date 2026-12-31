//! End-to-end tests covering strict handshake validation, `2026-07-28` server
//! request rejection, MRTR exhaustion and empty-result guards, float-form task
//! numbers, concurrent `drive_task` input handling, empty-result RPC validation,
//! SEP-2549 cache upgrades (`CacheConfig`, custom `_meta` bypass, MRTR retry
//! eviction, stale-on-error), elicitation `INVALID_PARAMS` without handler,
//! lenient decode field-path preservation, `InboundStreamOrigin`,
//! `SubscriptionEnd::ServerCancelled`, `arguments_map`, and `ClientTransport`.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split};
use tokio::sync::{Barrier, mpsc};
use turbomcp_client::{
    CacheConfig, CallOptions, Client, ClientBuilder, ClientError, ClientResult, ClientTransport,
    ConnectMode, DirectRequest, DirectRequestFuture, ElicitationHandler, HandlerContext,
    InboundStreamOrigin, LogLevel, OutboundRequest, RequestObserver, RequestScope, SamplingHandler,
    SubscriptionEnd,
};
use turbomcp_core::codec::SerdeJsonCodec;
use turbomcp_core::{
    Extensions, JsonRpcError, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    RequestId, codes,
};
use turbomcp_protocol::neutral;
use turbomcp_service::io::LineTransport;
use turbomcp_service::{
    HttpFailure, RelatedRequest, Transport, TransportCapabilities, TransportFailure,
};

fn result_for(frame: &Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": frame.get("id").cloned().unwrap_or(Value::Null),
        "result": result
    })
}

fn discover_ok() -> Value {
    json!({
        "capabilities": {
            "tools": {},
            "resources": {},
            "prompts": {}
        },
        "supportedVersions": ["2026-07-28"],
        "resultType": "complete",
        "cacheScope": "private",
        "ttlMs": 0
    })
}

fn init_ok() -> Value {
    json!({
        "protocolVersion": "2025-11-25",
        "capabilities": {
            "tools": {},
            "resources": { "subscribe": true },
            "logging": {},
            "tasks": { "list": {}, "cancel": {}, "requests": { "tools": { "call": {} } } }
        },
        "serverInfo": { "name": "scripted", "version": "1.0.0" }
    })
}

async fn connect_raw<F>(
    builder: ClientBuilder,
    mut frames_for: F,
) -> ClientResult<(Client, Arc<Mutex<Vec<Value>>>)>
where
    F: FnMut(&str, &Value) -> Vec<Value> + Send + 'static,
{
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let answers: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = Arc::clone(&answers);
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).expect("valid client json");
            let Some(method) = frame.get("method").and_then(Value::as_str) else {
                seen.lock().unwrap().push(frame);
                continue;
            };
            for out in frames_for(method, &frame) {
                if wr.write_all(format!("{out}\n").as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    });
    let (rd, wr) = split(client_io);
    let client = builder
        .connect(LineTransport::new(BufReader::new(rd), wr, SerdeJsonCodec))
        .await?;
    Ok((client, answers))
}

async fn connect_modern<F>(
    builder: ClientBuilder,
    mut frames_for: F,
) -> (Client, Arc<Mutex<Vec<Value>>>)
where
    F: FnMut(&str, &Value) -> Vec<Value> + Send + 'static,
{
    connect_raw(
        builder.with_connect_mode(ConnectMode::Stateless),
        move |method, frame| match method {
            "server/discover" => vec![result_for(frame, discover_ok())],
            other => frames_for(other, frame),
        },
    )
    .await
    .expect("modern handshake")
}

async fn connect_legacy<F>(
    builder: ClientBuilder,
    mut frames_for: F,
) -> (Client, Arc<Mutex<Vec<Value>>>)
where
    F: FnMut(&str, &Value) -> Vec<Value> + Send + 'static,
{
    connect_raw(
        builder.with_connect_mode(ConnectMode::Stateful),
        move |method, frame| match method {
            "initialize" => vec![result_for(frame, init_ok())],
            "notifications/initialized" => frames_for(method, frame),
            other => frames_for(other, frame),
        },
    )
    .await
    .expect("legacy handshake")
}

#[derive(Clone, Default)]
struct CountingElicit(Arc<AtomicUsize>);

#[async_trait]
impl ElicitationHandler for CountingElicit {
    async fn elicit(
        &self,
        _ctx: &HandlerContext,
        _request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        self.0.fetch_add(1, SeqCst);
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            Map::new(),
        ))
    }
}

// ---- 2026-07-28 server request rejection (including ping) -------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ping_and_all_server_requests_return_method_not_found_on_2026_07_28_stdio() {
    let elicit = CountingElicit::default();
    let runs = Arc::clone(&elicit.0);
    let (client, answers) = connect_modern(
        ClientBuilder::new("strict-2026", "1.0.0").with_elicitation(elicit),
        |method, frame| match method {
            "tools/list" => vec![
                json!({ "jsonrpc": "2.0", "id": "p1", "method": "ping" }),
                json!({ "jsonrpc": "2.0", "id": "r1", "method": "roots/list" }),
                json!({
                    "jsonrpc": "2.0",
                    "id": "e1",
                    "method": "elicitation/create",
                    "params": { "message": "?", "requestedSchema": { "type": "object", "properties": {} } }
                }),
                result_for(frame, json!({ "tools": [], "resultType": "complete" })),
            ],
            other => panic!("unexpected method {other}"),
        },
    )
    .await;

    client.list_tools().await.expect("list");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if answers.lock().unwrap().len() >= 3 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected 3 error replies"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let replies = answers.lock().unwrap().clone();
    assert_eq!(replies.len(), 3);
    for reply in &replies {
        assert_eq!(reply["error"]["code"], codes::METHOD_NOT_FOUND, "{reply}");
    }
    assert_eq!(runs.load(SeqCst), 0, "handler must never run on 2026-07-28");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ping_from_server_still_succeeds_on_2025_11_25() {
    let (_client, answers) = connect_legacy(ClientBuilder::new("legacy", "1.0.0"), |method, _| {
        if method == "notifications/initialized" {
            vec![json!({ "jsonrpc": "2.0", "id": "srv-ping", "method": "ping" })]
        } else {
            Vec::new()
        }
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let reply = loop {
        if let Some(reply) = answers.lock().unwrap().first().cloned() {
            break reply;
        }
        assert!(tokio::time::Instant::now() < deadline, "ping answered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(reply["id"], "srv-ping");
    assert_eq!(reply["result"], json!({}));
}

// ---- Strict handshake version validation ------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_handshake_rejects_missing_non_string_and_empty_protocol_version() {
    let bad_payloads = [
        json!({ "capabilities": {}, "serverInfo": { "name": "s", "version": "1" } }),
        json!({ "protocolVersion": null, "capabilities": {}, "serverInfo": { "name": "s", "version": "1" } }),
        json!({ "protocolVersion": 20251125, "capabilities": {}, "serverInfo": { "name": "s", "version": "1" } }),
        json!({ "protocolVersion": "", "capabilities": {}, "serverInfo": { "name": "s", "version": "1" } }),
    ];
    for payload in bad_payloads {
        let p = payload.clone();
        let err = connect_raw(
            ClientBuilder::new("strict", "1.0.0").with_connect_mode(ConnectMode::Stateful),
            move |method, frame| {
                assert_eq!(method, "initialize");
                vec![result_for(frame, p.clone())]
            },
        )
        .await
        .expect_err("invalid protocolVersion must fail");
        assert!(
            matches!(err, ClientError::Decode(_)),
            "expected Decode for {payload}, got {err:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modern_and_auto_handshake_reject_missing_or_invalid_supported_versions() {
    let bad_payloads = [
        json!({ "capabilities": {}, "resultType": "complete" }),
        json!({ "capabilities": {}, "supportedVersions": "2026-07-28", "resultType": "complete" }),
        json!({ "capabilities": {}, "supportedVersions": [], "resultType": "complete" }),
        json!({ "capabilities": {}, "supportedVersions": [123], "resultType": "complete" }),
        json!({ "capabilities": {}, "supportedVersions": [""], "resultType": "complete" }),
    ];
    for mode in [ConnectMode::Stateless, ConnectMode::Auto] {
        for payload in &bad_payloads {
            let p = payload.clone();
            let err = connect_raw(
                ClientBuilder::new("strict", "1.0.0").with_connect_mode(mode),
                move |method, frame| {
                    assert_eq!(method, "server/discover");
                    vec![result_for(frame, p.clone())]
                },
            )
            .await
            .expect_err("invalid supportedVersions must fail");
            assert!(
                matches!(err, ClientError::Decode(_)),
                "mode={mode:?}, payload={payload}: got {err:?}"
            );
        }
    }
}

// ---- MRTR hardening (final round skip + empty InputRequiredResult) ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mrtr_skips_input_handlers_and_sleep_on_final_round() {
    // 1) Input-request exhaustion: 16 rounds from server -> 15 handler calls (0 on final round).
    let elicit = CountingElicit::default();
    let handler_calls = Arc::clone(&elicit.0);
    let server_rounds = Arc::new(AtomicUsize::new(0));
    let rounds_c = Arc::clone(&server_rounds);
    let (client, _) = connect_modern(
        ClientBuilder::new("mrtr-cap", "1.0.0").with_elicitation(elicit),
        move |method, frame| match method {
            "tools/call" => {
                let n = rounds_c.fetch_add(1, SeqCst);
                vec![result_for(
                    frame,
                    json!({
                        "resultType": "input_required",
                        "requestState": format!("s{n}"),
                        "inputRequests": {
                            format!("k{n}"): {
                                "method": "elicitation/create",
                                "params": {
                                    "message": "again",
                                    "requestedSchema": { "type": "object", "properties": {} }
                                }
                            }
                        }
                    }),
                )]
            }
            other => panic!("unexpected {other}"),
        },
    )
    .await;
    let err = client
        .call_tool("loop")
        .arguments_map(Map::new())
        .await
        .expect_err("must exhaust");
    assert!(
        matches!(err, ClientError::MrtrExhausted { rounds: 16 }),
        "{err:?}"
    );
    assert_eq!(server_rounds.load(SeqCst), 16);
    assert_eq!(
        handler_calls.load(SeqCst),
        15,
        "final round must not invoke input handlers"
    );

    // 2) State-only final round: rounds 0..14 use fast inputRequests, round 15
    // returns state-only `requestState` -> must bail immediately with zero sleep.
    let elicit2 = CountingElicit::default();
    let handler_calls2 = Arc::clone(&elicit2.0);
    let server_rounds2 = Arc::new(AtomicUsize::new(0));
    let rounds_c2 = Arc::clone(&server_rounds2);
    let (client2, _) = connect_modern(
        ClientBuilder::new("mrtr-sleep", "1.0.0").with_elicitation(elicit2),
        move |method, frame| match method {
            "tools/call" => {
                let n = rounds_c2.fetch_add(1, SeqCst);
                if n < 15 {
                    vec![result_for(
                        frame,
                        json!({
                            "resultType": "input_required",
                            "inputRequests": {
                                format!("k{n}"): {
                                    "method": "elicitation/create",
                                    "params": {
                                        "message": "fast",
                                        "requestedSchema": { "type": "object", "properties": {} }
                                    }
                                }
                            }
                        }),
                    )]
                } else {
                    vec![result_for(
                        frame,
                        json!({
                            "resultType": "input_required",
                            "requestState": "no-sleep-on-final-round"
                        }),
                    )]
                }
            }
            other => panic!("unexpected {other}"),
        },
    )
    .await;
    let started = Instant::now();
    let err = client2
        .call_tool("loop-sleep")
        .arguments_map(Map::new())
        .await
        .expect_err("must exhaust");
    assert!(
        matches!(err, ClientError::MrtrExhausted { rounds: 16 }),
        "{err:?}"
    );
    assert_eq!(server_rounds2.load(SeqCst), 16);
    assert_eq!(handler_calls2.load(SeqCst), 15);
    assert!(
        started.elapsed() < Duration::from_millis(90),
        "final state-only round must not sleep (elapsed {:?})",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mrtr_rejects_empty_input_required_and_bad_request_state_immediately() {
    let cases = [
        json!({ "resultType": "input_required" }),
        json!({ "resultType": "input_required", "inputRequests": {} }),
        json!({ "resultType": "input_required", "requestState": 42 }),
        json!({ "resultType": "input_required", "inputRequests": [] }),
    ];
    for body in cases {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        let body_c = body.clone();
        let (client, _) = connect_modern(
            ClientBuilder::new("mrtr-bad", "1.0.0").with_elicitation(CountingElicit::default()),
            move |method, frame| match method {
                "tools/call" => {
                    calls_c.fetch_add(1, SeqCst);
                    vec![result_for(frame, body_c.clone())]
                }
                other => panic!("unexpected {other}"),
            },
        )
        .await;
        let err = client
            .call_tool("bad")
            .arguments_map(Map::new())
            .await
            .expect_err("must fail immediately");
        assert!(
            matches!(err, ClientError::Protocol(_)),
            "body={body}: expected Protocol error, got {err:?}"
        );
        assert_eq!(
            calls.load(SeqCst),
            1,
            "body={body}: must fail on first round without retrying"
        );
    }
}

// ---- Float-form task numbers, concurrent drive_task, with_tasks -------------

#[test]
fn client_builder_with_tasks_declares_tasks_extension() {
    let builder = ClientBuilder::new("tasker", "1.0.0").with_tasks();
    let caps = builder.capabilities();
    let exts = caps.extensions.expect("extensions declared");
    assert!(exts.contains_key(turbomcp_protocol::ext_tasks::EXTENSION_ID));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drive_task_handles_float_numbers_and_runs_input_requests_concurrently() {
    struct BarrierHandler(Arc<Barrier>);

    #[async_trait]
    impl ElicitationHandler for BarrierHandler {
        async fn elicit(
            &self,
            _ctx: &HandlerContext,
            _request: neutral::ElicitParams,
        ) -> ClientResult<neutral::ElicitOutcome> {
            self.0.wait().await;
            Ok(neutral::ElicitOutcome::new(
                neutral::ElicitAction::Accept,
                Map::new(),
            ))
        }
    }

    #[async_trait]
    impl SamplingHandler for BarrierHandler {
        async fn create_message(
            &self,
            _ctx: &HandlerContext,
            _params: neutral::CreateMessageParams,
        ) -> ClientResult<neutral::CreateMessageResult> {
            self.0.wait().await;
            Ok(neutral::CreateMessageResult::text("m", "ok"))
        }
    }

    let barrier = Arc::new(Barrier::new(2));
    let updated_keys: Arc<Mutex<Vec<String>>> = Arc::default();
    let updated_c = Arc::clone(&updated_keys);
    let (client, _) = connect_modern(
        ClientBuilder::new("concurrent-task", "1.0.0")
            .with_tasks()
            .with_elicitation(BarrierHandler(Arc::clone(&barrier)))
            .with_sampling(BarrierHandler(Arc::clone(&barrier))),
        move |method, frame| match method {
            "tools/call" => {
                if frame["params"]["name"] == "fail-float" {
                    vec![result_for(
                        frame,
                        json!({
                            "resultType": "task",
                            "taskId": "t-fail",
                            "status": "failed",
                            "createdAt": "2026-01-01T00:00:00Z",
                            "lastUpdatedAt": "2026-01-01T00:00:00Z",
                            "ttlMs": 60000.0,
                            "pollIntervalMs": 10.0,
                            "error": { "code": -32602.0, "message": "float invalid params" }
                        }),
                    )]
                } else {
                    vec![result_for(
                        frame,
                        json!({
                            "resultType": "task",
                            "taskId": "t-par",
                            "status": "input_required",
                            "createdAt": "2026-01-01T00:00:00Z",
                            "lastUpdatedAt": "2026-01-01T00:00:00Z",
                            "ttlMs": 60000.0,
                            "pollIntervalMs": 10.0,
                            "inputRequests": {
                                "k-elicit": {
                                    "method": "elicitation/create",
                                    "params": {
                                        "message": "?",
                                        "requestedSchema": { "type": "object", "properties": {} }
                                    }
                                },
                                "k-sample": {
                                    "method": "sampling/createMessage",
                                    "params": { "messages": [], "maxTokens": 8 }
                                }
                            }
                        }),
                    )]
                }
            }
            "tasks/update" => {
                let mut keys: Vec<String> = frame["params"]["inputResponses"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect();
                keys.sort();
                *updated_c.lock().unwrap() = keys;
                vec![result_for(frame, json!({ "resultType": "complete" }))]
            }
            "tasks/get" => vec![result_for(
                frame,
                json!({
                    "taskId": "t-par",
                    "status": "completed",
                    "createdAt": "2026-01-01T00:00:00Z",
                    "lastUpdatedAt": "2026-01-01T00:00:01Z",
                    "ttlMs": 60000.0,
                    "pollIntervalMs": 10.0,
                    "result": {
                        "content": [{ "type": "text", "text": "parallel-done" }],
                        "resultType": "complete"
                    }
                }),
            )],
            other => panic!("unexpected {other}"),
        },
    )
    .await;

    // 1) Concurrent input handling: only completes because both handlers hit Barrier(2) together.
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_tool("par").arguments_map(Map::new()),
    )
    .await
    .expect("drive_task must run inputRequests concurrently")
    .expect("task completed");
    assert_eq!(res.text_content().as_deref(), Some("parallel-done"));
    assert_eq!(*updated_keys.lock().unwrap(), vec!["k-elicit", "k-sample"]);

    // 2) Float-form task error code (-32602.0) is preserved as INVALID_PARAMS.
    let err = client
        .call_tool("fail-float")
        .arguments_map(Map::new())
        .await
        .expect_err("failed task");
    assert_eq!(err.rpc_code(), Some(codes::INVALID_PARAMS), "{err:?}");

    // 3) TaskInfo::from_wire parses float-form ttlMs / pollIntervalMs.
    let info = client.task_get("t-par").await.expect("task_get");
    assert_eq!(info.ttl, Some(Duration::from_millis(60_000)));
    assert_eq!(info.poll_interval, Some(Duration::from_millis(10)));
}

// ---- Empty-result RPC shape validation --------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_result_rpcs_accept_meta_and_reject_malformed_shapes() {
    let reply_slot: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({})));
    let slot_c = Arc::clone(&reply_slot);
    let (legacy, _) = connect_legacy(
        ClientBuilder::new("empty-leg", "1.0.0"),
        move |method, frame| {
            if method == "notifications/initialized" {
                return Vec::new();
            }
            vec![result_for(frame, slot_c.lock().unwrap().clone())]
        },
    )
    .await;

    // Valid empty shapes on legacy methods.
    for valid in [
        json!({}),
        json!({ "_meta": { "trace": "ok" } }),
        json!({ "resultType": "complete", "_meta": {} }),
    ] {
        *reply_slot.lock().unwrap() = valid.clone();
        legacy
            .ping()
            .await
            .unwrap_or_else(|e| panic!("ping {valid}: {e}"));
        legacy
            .subscribe_resource("file:///a")
            .await
            .unwrap_or_else(|e| panic!("subscribe {valid}: {e}"));
        legacy
            .unsubscribe_resource("file:///a")
            .await
            .unwrap_or_else(|e| panic!("unsubscribe {valid}: {e}"));
        legacy
            .set_level(LogLevel::Info)
            .await
            .unwrap_or_else(|e| panic!("set_level {valid}: {e}"));
        legacy
            .task_cancel("t-1")
            .await
            .unwrap_or_else(|e| panic!("task_cancel {valid}: {e}"));
    }

    // Legacy 2025-11-25 `tasks/cancel` also accepts a valid CancelTaskResult task object.
    *reply_slot.lock().unwrap() = json!({
        "taskId": "t-1",
        "status": "cancelled",
        "createdAt": "2026-01-01T00:00:00Z",
        "lastUpdatedAt": "2026-01-01T00:00:01Z"
    });
    legacy
        .task_cancel("t-1")
        .await
        .expect("legacy CancelTaskResult");

    // Invalid shapes rejected across all 5 methods.
    for bad in [
        json!(null),
        json!(42),
        json!([]),
        json!("ok"),
        json!({ "tools": [] }),
        json!({ "_meta": "not-an-object" }),
    ] {
        *reply_slot.lock().unwrap() = bad.clone();
        assert!(
            matches!(legacy.ping().await, Err(ClientError::Decode(_))),
            "ping {bad}"
        );
        assert!(
            matches!(
                legacy.subscribe_resource("file:///a").await,
                Err(ClientError::Decode(_))
            ),
            "subscribe {bad}"
        );
        assert!(
            matches!(
                legacy.unsubscribe_resource("file:///a").await,
                Err(ClientError::Decode(_))
            ),
            "unsubscribe {bad}"
        );
        assert!(
            matches!(
                legacy.set_level(LogLevel::Warning).await,
                Err(ClientError::Decode(_))
            ),
            "set_level {bad}"
        );
        assert!(
            matches!(legacy.task_cancel("t-1").await, Err(ClientError::Decode(_))),
            "legacy task_cancel {bad}"
        );
    }

    // On 2026-07-28, `tasks/cancel` strictly expects an empty result object.
    let modern_slot: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({ "resultType": "complete" })));
    let mslot_c = Arc::clone(&modern_slot);
    let (modern, _) = connect_modern(
        ClientBuilder::new("empty-mod", "1.0.0"),
        move |method, frame| {
            assert_eq!(method, "tasks/cancel");
            vec![result_for(frame, mslot_c.lock().unwrap().clone())]
        },
    )
    .await;
    modern.task_cancel("t-2").await.expect("complete ack");
    *modern_slot.lock().unwrap() = json!({ "resultType": "complete", "unexpected": true });
    assert!(matches!(
        modern.task_cancel("t-2").await,
        Err(ClientError::Decode(_))
    ));
}

// ---- SEP-2549 cache upgrades (custom _meta bypass, MRTR eviction, stale) ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_bypasses_custom_meta_but_caches_observability_meta() {
    let list_calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&list_calls);
    let (client, _) = connect_modern(
        ClientBuilder::new("cache-meta", "1.0.0").with_response_cache(true),
        move |method, frame| match method {
            "tools/list" => {
                let n = calls_c.fetch_add(1, SeqCst) + 1;
                let tenant = frame
                    .pointer("/params/_meta/com.example~1tenant")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                vec![result_for(
                    frame,
                    json!({
                        "tools": [{ "name": format!("{tenant}-{n}"), "inputSchema": { "type": "object" } }],
                        "resultType": "complete",
                        "cacheScope": "private",
                        "ttlMs": 60000
                    }),
                )]
            }
            other => panic!("unexpected {other}"),
        },
    )
    .await;

    // 1) Baseline call populates cache.
    let first = client.list_tools().await.unwrap();
    assert_eq!(first.tools[0].name, "default-1");

    // 2) Observability `_meta` (`traceparent`, `tracestate`, `baggage`) hits cache.
    let traced = client
        .list_tools()
        .meta(
            "traceparent",
            json!("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
        )
        .meta("tracestate", json!("k=v"))
        .meta("baggage", json!("user=1"))
        .await
        .unwrap();
    assert_eq!(traced.tools[0].name, "default-1");
    assert_eq!(list_calls.load(SeqCst), 1);

    // 3) Custom non-observability `_meta` bypasses cache (neither reads nor poisons it).
    let tenant_a = client
        .list_tools()
        .meta("com.example/tenant", json!("acme"))
        .await
        .unwrap();
    assert_eq!(tenant_a.tools[0].name, "acme-2");
    let tenant_b = client
        .list_tools()
        .meta("com.example/tenant", json!("globex"))
        .await
        .unwrap();
    assert_eq!(tenant_b.tools[0].name, "globex-3");
    assert_eq!(list_calls.load(SeqCst), 3);

    // 4) Un-scoped call still gets the cached default entry.
    let still_cached = client.list_tools().await.unwrap();
    assert_eq!(still_cached.tools[0].name, "default-1");
    assert_eq!(list_calls.load(SeqCst), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_config_serve_stale_on_error_honors_transient_vs_non_transient() {
    #[derive(Clone, Copy)]
    enum Mode {
        Fresh,
        Http503,
        Http401,
        Http403,
        RpcError,
        BadJson,
    }

    struct StaleDirect {
        mode: Arc<Mutex<Mode>>,
    }

    impl DirectRequest for StaleDirect {
        fn supports_direct_requests(&self) -> bool {
            true
        }

        fn try_send_direct<'a>(
            &'a self,
            request: &'a JsonRpcRequest,
            _facts: &'a Extensions,
        ) -> Option<DirectRequestFuture<'a>> {
            if request.method != "tools/list" {
                return None;
            }
            let id = request.id.clone();
            let mode = *self.mode.lock().unwrap();
            Some(Box::pin(async move {
                match mode {
                    Mode::Fresh => Ok((
                        JsonRpcResponse::success(
                            id,
                            json!({
                                "tools": [{ "name": "cached-tool", "inputSchema": { "type": "object" } }],
                                "resultType": "complete",
                                "ttlMs": 30
                            }),
                        ),
                        Extensions::new(),
                    )),
                    Mode::Http503 => {
                        let mut facts = Extensions::new();
                        facts.insert(TransportFailure::Http(HttpFailure::new(503, "down")));
                        Ok((
                            JsonRpcResponse::error(
                                id,
                                JsonRpcError {
                                    code: codes::INTERNAL_ERROR,
                                    message: "down".into(),
                                    data: None,
                                },
                            ),
                            facts,
                        ))
                    }
                    Mode::Http401 => {
                        let mut facts = Extensions::new();
                        facts.insert(TransportFailure::Http(HttpFailure::new(401, "unauth")));
                        Ok((
                            JsonRpcResponse::error(
                                id,
                                JsonRpcError {
                                    code: codes::INTERNAL_ERROR,
                                    message: "unauth".into(),
                                    data: None,
                                },
                            ),
                            facts,
                        ))
                    }
                    Mode::Http403 => {
                        let mut facts = Extensions::new();
                        facts.insert(TransportFailure::Http(HttpFailure::new(403, "forbidden")));
                        Ok((
                            JsonRpcResponse::error(
                                id,
                                JsonRpcError {
                                    code: codes::INTERNAL_ERROR,
                                    message: "forbidden".into(),
                                    data: None,
                                },
                            ),
                            facts,
                        ))
                    }
                    Mode::RpcError => Ok((
                        JsonRpcResponse::error(
                            id,
                            JsonRpcError {
                                code: codes::INTERNAL_ERROR,
                                message: "rpc boom".into(),
                                data: None,
                            },
                        ),
                        Extensions::new(),
                    )),
                    Mode::BadJson => Ok((
                        JsonRpcResponse::success(
                            id,
                            json!({ "tools": "corrupt", "resultType": "complete" }),
                        ),
                        Extensions::new(),
                    )),
                }
            }))
        }
    }

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame.get("method").and_then(Value::as_str) == Some("server/discover") {
                let out = result_for(&frame, discover_ok());
                wr.write_all(format!("{out}\n").as_bytes()).await.unwrap();
            }
        }
    });

    let mode = Arc::new(Mutex::new(Mode::Fresh));
    let (rd, wr) = split(client_io);
    let client = ClientBuilder::new("stale-test", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .with_cache_config(
            CacheConfig::new()
                .with_max_bytes(1024 * 1024)
                .with_max_ttl(Duration::from_secs(60))
                .with_serve_stale_on_error(true),
        )
        .connect_with_direct(
            LineTransport::new(BufReader::new(rd), wr, SerdeJsonCodec),
            Arc::new(StaleDirect {
                mode: Arc::clone(&mode),
            }),
        )
        .await
        .expect("connected");

    // Prime the cache, then let the 30ms TTL expire.
    let tools = client.list_tools().await.expect("initial");
    assert_eq!(tools.tools[0].name, "cached-tool");
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 503 transient failure -> serves stale cached entry.
    *mode.lock().unwrap() = Mode::Http503;
    let stale = client.list_tools().await.expect("served stale on 503");
    assert_eq!(stale.tools[0].name, "cached-tool");

    // 401 -> MUST NOT serve stale.
    *mode.lock().unwrap() = Mode::Http401;
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::Http(ref f)) if f.status == 401
    ));

    // 403 -> MUST NOT serve stale.
    *mode.lock().unwrap() = Mode::Http403;
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::Http(ref f)) if f.status == 403
    ));

    // JSON-RPC error -> MUST NOT serve stale.
    *mode.lock().unwrap() = Mode::RpcError;
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::Rpc(_))
    ));

    // Decode error -> MUST NOT serve stale.
    *mode.lock().unwrap() = Mode::BadJson;
    assert!(matches!(
        client.list_tools().await,
        Err(ClientError::Decode(_))
    ));

    // Cancelled -> MUST NOT serve stale.
    let cancel = turbomcp_core::CancellationToken::new();
    cancel.cancel();
    *mode.lock().unwrap() = Mode::Http503;
    assert!(matches!(
        client.list_tools().cancel(cancel).await,
        Err(ClientError::Cancelled)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mrtr_retry_evicts_previously_cached_resource_entry() {
    let phase = Arc::new(AtomicUsize::new(0));
    let phase_c = Arc::clone(&phase);
    let (client, _) = connect_modern(
        ClientBuilder::new("mrtr-evict", "1.0.0")
            .with_cache_config(CacheConfig::new().with_serve_stale_on_error(true))
            .with_elicitation(CountingElicit::default()),
        move |method, frame| match method {
            "resources/read" => {
                let p = phase_c.load(SeqCst);
                if p == 0 {
                    vec![result_for(
                        frame,
                        json!({
                            "contents": [{ "uri": "vault://k", "text": "v1" }],
                            "resultType": "complete",
                            "ttlMs": 20
                        }),
                    )]
                } else if p == 1 {
                    if frame["params"].get("inputResponses").is_none() {
                        vec![result_for(
                            frame,
                            json!({
                                "resultType": "input_required",
                                "inputRequests": {
                                    "pin": {
                                        "method": "elicitation/create",
                                        "params": {
                                            "message": "PIN?",
                                            "requestedSchema": { "type": "object", "properties": {} }
                                        }
                                    }
                                }
                            }),
                        )]
                    } else {
                        vec![result_for(
                            frame,
                            json!({
                                "contents": [{ "uri": "vault://k", "text": "v2-retried" }],
                                "resultType": "complete",
                                "ttlMs": 60000
                            }),
                        )]
                    }
                } else {
                    vec![json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "error": { "code": codes::INTERNAL_ERROR, "message": "gone" }
                    })]
                }
            }
            other => panic!("unexpected {other}"),
        },
    )
    .await;

    let first = client.read_resource("vault://k").await.unwrap();
    assert_eq!(first.contents.len(), 1);
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Now expire -> MRTR retry succeeds -> must evict old stale entry AND not cache new one.
    phase.store(1, SeqCst);
    let second = client.read_resource("vault://k").await.unwrap();
    assert_eq!(second.contents.len(), 1);

    // Subsequent call must hit the server (not cached) and fail with the server's RPC error.
    phase.store(2, SeqCst);
    assert!(matches!(
        client.read_resource("vault://k").await,
        Err(ClientError::Rpc(_))
    ));
}

// ---- Elicitation without handler returns INVALID_PARAMS ---------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elicitation_without_handler_returns_invalid_params_inline_and_mrtr() {
    // 1) Inline 2025-11-25 server request (`connection.rs` no-handler path).
    let (_legacy, answers) =
        connect_legacy(ClientBuilder::new("no-elicit", "1.0.0"), |method, _| {
            if method == "notifications/initialized" {
                vec![json!({
                    "jsonrpc": "2.0",
                    "id": "e-inline",
                    "method": "elicitation/create",
                    "params": {
                        "mode": "form",
                        "message": "?",
                        "requestedSchema": { "type": "object", "properties": {} }
                    }
                })]
            } else {
                Vec::new()
            }
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let reply = loop {
        if let Some(reply) = answers.lock().unwrap().first().cloned() {
            break reply;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(reply["id"], "e-inline");
    assert_eq!(reply["error"]["code"], codes::INVALID_PARAMS, "{reply}");

    // 2) 2026-07-28 MRTR `inputRequests` (`tasks.rs`).
    let (modern, _) = connect_modern(
        ClientBuilder::new("no-elicit-mrtr", "1.0.0"),
        |method, frame| match method {
            "tools/call" => vec![result_for(
                frame,
                json!({
                    "resultType": "input_required",
                    "inputRequests": {
                        "k1": {
                            "method": "elicitation/create",
                            "params": {
                                "mode": "url",
                                "message": "Sign in",
                                "url": "https://example.com"
                            }
                        }
                    }
                }),
            )],
            other => panic!("unexpected {other}"),
        },
    )
    .await;
    let err = modern
        .call_tool("needs-elicit")
        .arguments_map(Map::new())
        .await
        .expect_err("no elicitation handler");
    assert!(
        matches!(&err, ClientError::InputHandler { source, .. } if source.code == codes::INVALID_PARAMS),
        "{err:?}"
    );
}

// ---- Lenient decode preserves serde_path_to_error field paths ---------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lenient_decode_preserves_field_paths_on_non_item_errors() {
    let reply_slot: Arc<Mutex<Value>> = Arc::new(Mutex::new(Value::Null));
    let slot_c = Arc::clone(&reply_slot);
    let (client, _) = connect_modern(
        ClientBuilder::new("lenient-paths", "1.0.0")
            .with_response_cache(false)
            .with_lenient_lists(true)
            .with_lenient_tool_results(true),
        move |_method, frame| vec![result_for(frame, slot_c.lock().unwrap().clone())],
    )
    .await;

    // 1) Non-array `tools` field.
    *reply_slot.lock().unwrap() = json!({ "tools": "not-a-list", "resultType": "complete" });
    let Err(ClientError::Decode(msg)) = client.list_tools().await else {
        panic!("expected decode error");
    };
    assert!(msg.starts_with("tools:"), "expected field path, got: {msg}");

    // 2) Valid `tools` array, invalid sibling `nextCursor`.
    *reply_slot.lock().unwrap() =
        json!({ "tools": [], "nextCursor": 123, "resultType": "complete" });
    let Err(ClientError::Decode(msg)) = client.list_tools().await else {
        panic!("expected decode error");
    };
    assert!(
        msg.starts_with("nextCursor:"),
        "expected nextCursor field path, got: {msg}"
    );

    // 3) Valid `content` array, invalid sibling `isError`.
    *reply_slot.lock().unwrap() =
        json!({ "content": [], "isError": "yes", "resultType": "complete" });
    let Err(ClientError::Decode(msg)) = client.call_tool("t").arguments_map(Map::new()).await
    else {
        panic!("expected decode error");
    };
    assert!(
        msg.starts_with("isError:"),
        "expected isError field path, got: {msg}"
    );
}

// ---- InboundStreamOrigin & SubscriptionEnd::ServerCancelled -----------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_context_surfaces_inbound_stream_origin() {
    struct OriginTransport {
        out_tx: mpsc::Sender<JsonRpcMessage>,
        in_rx: mpsc::Receiver<(JsonRpcMessage, Extensions)>,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("origin transport error")]
    struct OriginErr;

    impl Transport for OriginTransport {
        type Error = OriginErr;
        fn capabilities(&self) -> TransportCapabilities {
            TransportCapabilities::new().with_streamable_http()
        }
        async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
            self.out_tx.send(msg).await.map_err(|_| OriginErr)
        }
        async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
            Ok(self.in_rx.recv().await.map(|(m, _)| m))
        }
        async fn recv_with(&mut self) -> Result<Option<(JsonRpcMessage, Extensions)>, Self::Error> {
            Ok(self.in_rx.recv().await)
        }
        async fn close(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    type OriginLog = Arc<Mutex<Vec<(Option<RequestId>, InboundStreamOrigin)>>>;

    struct OriginSpy(OriginLog);

    #[async_trait]
    impl ElicitationHandler for OriginSpy {
        async fn elicit(
            &self,
            ctx: &HandlerContext,
            _request: neutral::ElicitParams,
        ) -> ClientResult<neutral::ElicitOutcome> {
            self.0
                .lock()
                .unwrap()
                .push((ctx.request_id.clone(), ctx.origin.clone()));
            Ok(neutral::ElicitOutcome::new(
                neutral::ElicitAction::Accept,
                Map::new(),
            ))
        }
    }

    let (out_tx, mut out_rx) = mpsc::channel(32);
    let (in_tx, in_rx) = mpsc::channel(32);
    let seen: OriginLog = Arc::default();

    let server = tokio::spawn(async move {
        // 1) initialize
        let JsonRpcMessage::Request(init) = out_rx.recv().await.unwrap() else {
            panic!("expected initialize");
        };
        in_tx
            .send((
                JsonRpcMessage::Response(JsonRpcResponse::success(
                    init.id,
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "origin-server", "version": "1.0.0" }
                    }),
                )),
                Extensions::new(),
            ))
            .await
            .unwrap();
        // 2) notifications/initialized
        let _ = out_rx.recv().await.unwrap();
        // 3) tools/call -> send one associated elicitation (RelatedRequest) and one unassociated
        let JsonRpcMessage::Request(call) = out_rx.recv().await.unwrap() else {
            panic!("expected tools/call");
        };
        let call_id = call.id.clone();
        let elicit_params = Some(json!({
            "message": "?",
            "requestedSchema": { "type": "object", "properties": {} }
        }));
        in_tx
            .send((
                JsonRpcMessage::Request(JsonRpcRequest::new(
                    "srv-assoc",
                    "elicitation/create",
                    elicit_params.clone(),
                )),
                Extensions::new().with(RelatedRequest(call_id.clone())),
            ))
            .await
            .unwrap();
        in_tx
            .send((
                JsonRpcMessage::Request(JsonRpcRequest::new(
                    "srv-unassoc",
                    "elicitation/create",
                    elicit_params,
                )),
                Extensions::new(),
            ))
            .await
            .unwrap();
        // Wait for both replies, then answer tools/call.
        let _ = out_rx.recv().await.unwrap();
        let _ = out_rx.recv().await.unwrap();
        in_tx
            .send((
                JsonRpcMessage::Response(JsonRpcResponse::success(
                    call_id.clone(),
                    json!({ "content": [{ "type": "text", "text": "ok" }] }),
                )),
                Extensions::new(),
            ))
            .await
            .unwrap();
        call_id
    });

    let client = ClientBuilder::new("origin-client", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_elicitation(OriginSpy(Arc::clone(&seen)))
        .connect(OriginTransport { out_tx, in_rx })
        .await
        .expect("connected");
    let res = client
        .call_tool("ask")
        .arguments_map(Map::new())
        .await
        .unwrap();
    assert_eq!(res.text_content().as_deref(), Some("ok"));
    let call_id = server.await.unwrap();

    let mut records = seen.lock().unwrap().clone();
    records.sort_by_key(|(id, _)| format!("{id:?}"));
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0],
        (
            Some(RequestId::String("srv-assoc".into())),
            InboundStreamOrigin::OutboundRequest(call_id)
        )
    );
    assert_eq!(
        records[1],
        (
            Some(RequestId::String("srv-unassoc".into())),
            InboundStreamOrigin::Unassociated
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_end_distinguishes_closed_and_server_cancelled_when_buffer_full() {
    let (client, _) = connect_modern(ClientBuilder::new("sub-end", "1.0.0"), |method, frame| {
        assert_eq!(method, "subscriptions/listen");
        let id = frame["id"].clone();
        let mut out = vec![json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": {
                "_meta": { "io.modelcontextprotocol/subscriptionId": id },
                "notifications": { "toolsListChanged": true }
            }
        })];
        // Flood past the 1024-item subscription channel buffer, then cancel from server.
        for _ in 0..1100 {
            out.push(json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
                "params": { "_meta": { "io.modelcontextprotocol/subscriptionId": id } }
            }));
        }
        out.push(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "server cancelled" }
        }));
        out
    })
    .await;

    let mut sub = client
        .listen(neutral::SubscriptionFilter::all_list_changed())
        .await
        .expect("listen");
    // Drain until stream closes; dedicated oneshot ensures ServerCancelled is never lost.
    while sub.next().await.is_some() {}
    assert_eq!(sub.end(), Some(SubscriptionEnd::ServerCancelled));

    // Contrast with graceful server response -> `SubscriptionEnd::Closed`.
    let (client2, _) = connect_modern(
        ClientBuilder::new("sub-closed", "1.0.0"),
        |method, frame| {
            assert_eq!(method, "subscriptions/listen");
            let id = frame["id"].clone();
            vec![
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/subscriptions/acknowledged",
                    "params": {
                        "_meta": { "io.modelcontextprotocol/subscriptionId": id },
                        "notifications": { "toolsListChanged": true }
                    }
                }),
                result_for(frame, json!({ "resultType": "complete" })),
            ]
        },
    )
    .await;
    let mut sub2 = client2
        .listen(neutral::SubscriptionFilter::all_list_changed())
        .await
        .expect("listen");
    assert!(sub2.next().await.is_none());
    assert_eq!(sub2.end(), Some(SubscriptionEnd::Closed));
}

// ---- Zero-copy arguments_map + ClientBuilder::connect_direct + observer -----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arguments_map_and_connect_direct_preserve_observer_and_notifications() {
    struct DirectAdapter<T> {
        inner: T,
        direct: Arc<dyn DirectRequest>,
    }

    impl<T: Transport> Transport for DirectAdapter<T> {
        type Error = T::Error;
        fn capabilities(&self) -> TransportCapabilities {
            self.inner.capabilities()
        }
        async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
            self.inner.send(msg).await
        }
        async fn send_with(
            &mut self,
            msg: JsonRpcMessage,
            facts: Extensions,
        ) -> Result<(), Self::Error> {
            self.inner.send_with(msg, facts).await
        }
        async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
            self.inner.recv().await
        }
        async fn recv_with(&mut self) -> Result<Option<(JsonRpcMessage, Extensions)>, Self::Error> {
            self.inner.recv_with().await
        }
        async fn close(self) -> Result<(), Self::Error> {
            self.inner.close().await
        }
    }

    impl<T: Transport> ClientTransport for DirectAdapter<T> {
        fn direct_requester(&self) -> Option<Arc<dyn DirectRequest>> {
            Some(Arc::clone(&self.direct))
        }
    }

    struct DirectEcho(Arc<AtomicUsize>);

    impl DirectRequest for DirectEcho {
        fn supports_direct_requests(&self) -> bool {
            true
        }

        fn try_send_direct<'a>(
            &'a self,
            request: &'a JsonRpcRequest,
            _facts: &'a Extensions,
        ) -> Option<DirectRequestFuture<'a>> {
            if request.method != "tools/call" {
                return None;
            }
            self.0.fetch_add(1, SeqCst);
            let id = request.id.clone();
            let n = request
                .params
                .as_ref()
                .and_then(|p| p.pointer("/arguments/n"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            Some(Box::pin(async move {
                Ok((
                    JsonRpcResponse::success(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": format!("{n}") }],
                            "structuredContent": { "doubled": n * 2 },
                            "resultType": "complete"
                        }),
                    ),
                    Extensions::new(),
                ))
            }))
        }
    }

    struct CountingObserver(Arc<AtomicUsize>);
    struct CountingScope;

    impl RequestObserver for CountingObserver {
        fn start(&self, req: &OutboundRequest<'_>) -> Box<dyn RequestScope> {
            if req.method == "tools/call" {
                self.0.fetch_add(1, SeqCst);
            }
            Box::new(CountingScope)
        }
    }

    impl RequestScope for CountingScope {
        fn finish(self: Box<Self>, _outcome: Result<&Value, &ClientError>) {}
    }

    let (mut server, client_pipe) = turbomcp_service::memory::pair();
    tokio::spawn(async move {
        let JsonRpcMessage::Request(discover) = server.recv().await.unwrap().unwrap() else {
            panic!("expected server/discover");
        };
        server
            .send(JsonRpcMessage::Response(JsonRpcResponse::success(
                discover.id,
                discover_ok(),
            )))
            .await
            .unwrap();
        // Also emit an unsolicited notification through the actor while direct calls run.
        server
            .send(JsonRpcMessage::Notification(JsonRpcNotification::new(
                "notifications/tools/list_changed",
                None,
            )))
            .await
            .unwrap();
        // Keep the server pipe open.
        let _ = server.recv().await;
    });

    let direct_count = Arc::new(AtomicUsize::new(0));
    let observed_count = Arc::new(AtomicUsize::new(0));
    let adapter = DirectAdapter {
        inner: client_pipe,
        direct: Arc::new(DirectEcho(Arc::clone(&direct_count))),
    };

    let client = ClientBuilder::new("direct-client", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .with_observer(Arc::new(CountingObserver(Arc::clone(&observed_count))))
        .connect_direct(adapter)
        .await
        .expect("connected via connect_direct");

    let mut args = Map::new();
    args.insert("n".into(), json!(21));
    let res = client
        .call_tool("echo")
        .arguments_map(args.clone())
        .options(&CallOptions::new())
        .await
        .expect("call_tool arguments_map");
    assert_eq!(res.text_content().as_deref(), Some("21"));

    #[derive(serde::Deserialize)]
    struct Doubled {
        doubled: i64,
    }
    let typed: Doubled = client
        .call_tool_as("echo")
        .arguments_map(args)
        .await
        .expect("call_tool_as arguments_map");
    assert_eq!(typed.doubled, 42);
    assert_eq!(direct_count.load(SeqCst), 2);
    assert_eq!(observed_count.load(SeqCst), 2);
}
