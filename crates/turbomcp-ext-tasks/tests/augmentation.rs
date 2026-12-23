//! `tools/call` task augmentation — `CreateTaskResult`
//! (`resultType: "task"`), polling to completion via `tasks/get`, and
//! cancellation — driven against a real [`VersionDispatcher`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tower::{Service, ServiceExt};
use turbomcp_core::{
    Identity, Implementation, JsonRpcMessage, JsonRpcRequest, McpError, McpRequest, McpResult,
};
use turbomcp_ext_tasks::{EXTENSION_ID, TasksExtension};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, TaskBackend, TaskError,
    TaskOwner, TaskStore, VersionDispatcher, WithTools,
};

#[derive(Clone)]
struct Tools;

/// Set when the `held` handler starts, and when its future is dropped.
static HELD_STARTED: AtomicBool = AtomicBool::new(false);
static HELD_DROPPED: AtomicBool = AtomicBool::new(false);
/// Set when the `tidy` handler finishes cleaning up after its cancel.
static TIDIED: AtomicBool = AtomicBool::new(false);

struct SetOnDrop(&'static AtomicBool);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl McpServerCore for Tools {
    fn server_info(&self) -> Implementation {
        Implementation::new("tools", "1.0.0")
    }
}

impl WithTools for Tools {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("echo", json!({"type": "object"})),
            neutral::Tool::new("slow", json!({"type": "object"})),
            neutral::Tool::new("boom", json!({"type": "object"})),
            neutral::Tool::new("held", json!({"type": "object"})),
            neutral::Tool::new("lengthy", json!({"type": "object"})),
            neutral::Tool::new("tidy", json!({"type": "object"})),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        match params.name.as_str() {
            // Waits for its cancel, then takes 400 ms to clean up.
            "tidy" => {
                ctx.base.cancellation.cancelled().await;
                tokio::time::sleep(Duration::from_millis(400)).await;
                TIDIED.store(true, Ordering::SeqCst);
                Ok(neutral::CallToolResult::text("tidied"))
            }
            "echo" => Ok(neutral::CallToolResult::text("echoed")),
            "slow" => {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(neutral::CallToolResult::text("eventually"))
            }
            // A JSON-RPC protocol error during execution ⇒ `failed` task.
            "boom" => Err(McpError::internal("kaboom")),
            "lengthy" => {
                tokio::time::sleep(Duration::from_millis(800)).await;
                Ok(neutral::CallToolResult::text("finished"))
            }
            // Never returns and ignores its cancellation token: only dropping
            // its future ends it.
            "held" => {
                let _dropped = SetOnDrop(&HELD_DROPPED);
                HELD_STARTED.store(true, Ordering::SeqCst);
                std::future::pending().await
            }
            other => Ok(neutral::CallToolResult::error(format!("unknown: {other}"))),
        }
    }
}

fn dispatcher() -> VersionDispatcher<Tools> {
    dispatcher_polled_every(Some(10))
}

fn dispatcher_polled_every(poll_interval_ms: Option<i64>) -> VersionDispatcher<Tools> {
    dispatcher_with(TasksExtension::new().with_poll_interval_ms(poll_interval_ms))
}

fn dispatcher_with(tasks: TasksExtension) -> VersionDispatcher<Tools> {
    configured(tasks, turbomcp_server::ServerConfig::new())
}

fn configured(
    tasks: TasksExtension,
    config: turbomcp_server::ServerConfig,
) -> VersionDispatcher<Tools> {
    VersionDispatcher::with_config(
        Tools,
        MethodRouter::new().with_tools(),
        config.with_extension(Arc::new(
            tasks.with_task_tools(["echo", "slow", "boom", "held", "lengthy", "tidy"]),
        )),
    )
}

fn draft_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": { "extensions": { EXTENSION_ID: {} } },
    })
}

async fn call(svc: &mut VersionDispatcher<Tools>, req: impl Into<McpRequest>) -> Value {
    let JsonRpcMessage::Response(r) = svc
        .ready()
        .await
        .unwrap()
        .call(req.into())
        .await
        .unwrap()
        .expect("a response")
    else {
        panic!("expected a response")
    };
    json!({
        "result": r.result,
        "error": r.error.map(|e| json!({ "code": e.code, "message": e.message })),
    })
}

async fn call_tool(svc: &mut VersionDispatcher<Tools>, id: i64, name: &str) -> Value {
    call(
        svc,
        JsonRpcRequest::new(
            id,
            "tools/call",
            Some(json!({ "name": name, "arguments": {}, "_meta": draft_meta() })),
        ),
    )
    .await
}

async fn get_task(svc: &mut VersionDispatcher<Tools>, id: i64, task_id: &str) -> Value {
    call(
        svc,
        JsonRpcRequest::new(
            id,
            "tasks/get",
            Some(json!({ "taskId": task_id, "_meta": draft_meta() })),
        ),
    )
    .await
}

/// Poll `tasks/get` until the task reaches a terminal status (or give up).
async fn poll_until_terminal(svc: &mut VersionDispatcher<Tools>, task_id: &str) -> Value {
    for i in 0..200 {
        let got = get_task(svc, 1000 + i, task_id).await;
        let status = got["result"]["status"].as_str().unwrap_or("");
        if matches!(status, "completed" | "failed" | "cancelled") {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("task {task_id} never reached a terminal status");
}

#[tokio::test]
async fn tools_call_becomes_a_task_and_completes() {
    let mut svc = dispatcher();
    let created = call_tool(&mut svc, 1, "echo").await;
    let result = &created["result"];
    assert_eq!(result["resultType"], "task", "got {result}");
    assert_eq!(result["status"], "working");
    assert_eq!(result["pollIntervalMs"], 10);
    let task_id = result["taskId"].as_str().expect("taskId").to_owned();

    let terminal = poll_until_terminal(&mut svc, &task_id).await;
    assert_eq!(terminal["result"]["resultType"], "complete");
    assert_eq!(terminal["result"]["status"], "completed");
    assert_eq!(terminal["result"]["result"]["content"][0]["text"], "echoed");
    assert_eq!(terminal["result"]["result"]["isError"], false);
}

/// The TTL is how long a finished task is kept: work that runs past it
/// finishes, and the `ttlMs` it reports counts from creation. A task is
/// stopped only by a time limit of its own.
#[tokio::test]
async fn a_task_runs_past_its_ttl_and_stops_only_at_its_time_limit() {
    let mut svc = dispatcher_with(
        TasksExtension::new()
            .with_ttl_ms(Some(100))
            .with_poll_interval_ms(Some(10)),
    );
    let created = call_tool(&mut svc, 1, "lengthy").await;
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let running = get_task(&mut svc, 2, &task_id).await;
    assert_eq!(running["result"]["status"], "working", "{running}");
    assert!(
        running["result"]["ttlMs"]
            .as_i64()
            .is_some_and(|ttl| ttl >= 400),
        "{running}"
    );
    let terminal = poll_until_terminal(&mut svc, &task_id).await;
    assert_eq!(terminal["result"]["status"], "completed", "{terminal}");
    assert_eq!(
        terminal["result"]["result"]["content"][0]["text"],
        "finished"
    );

    let mut svc = dispatcher_with(
        TasksExtension::new()
            .with_max_run_ms(Some(50))
            .with_poll_interval_ms(Some(10)),
    );
    let created = call_tool(&mut svc, 1, "slow").await;
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    let terminal = poll_until_terminal(&mut svc, &task_id).await;
    assert_eq!(terminal["result"]["status"], "failed", "{terminal}");
    assert!(terminal.to_string().contains("time limit"), "{terminal}");
}

/// A polling interval that isn't positive is no interval: the backend's
/// suggestion stands, rather than one a client can't use.
#[tokio::test]
async fn an_interval_that_is_not_positive_leaves_it_to_the_backend() {
    for interval in [None, Some(0), Some(-5)] {
        let mut svc = dispatcher_polled_every(interval);
        let created = call_tool(&mut svc, 1, "echo").await;
        let result = &created["result"];
        assert_eq!(result["resultType"], "task", "got {result}");
        assert_eq!(
            result["pollIntervalMs"],
            turbomcp_server::TaskStore::DEFAULT_POLL_INTERVAL_MS,
            "{interval:?}: {result}"
        );
    }
}

#[tokio::test]
async fn protocol_error_during_execution_is_a_failed_task() {
    let mut svc = dispatcher();
    let created = call_tool(&mut svc, 1, "boom").await;
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();

    let terminal = poll_until_terminal(&mut svc, &task_id).await;
    assert_eq!(terminal["result"]["status"], "failed");
    assert!(terminal["result"]["error"]["message"].as_str().is_some());
    assert!(terminal["result"].get("result").is_none());
}

#[tokio::test]
async fn cancel_transitions_to_cancelled() {
    let mut svc = dispatcher();
    let created = call_tool(&mut svc, 1, "slow").await;
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();

    // The task is still working (the handler sleeps 30s).
    let working = get_task(&mut svc, 2, &task_id).await;
    assert_eq!(working["result"]["status"], "working");

    // Cancel acks with an empty `complete` result, then the task reads back
    // `cancelled` immediately (the handler is dropped: `cancel_drops_the_handler`).
    let cancelled_ack = call(
        &mut svc,
        JsonRpcRequest::new(
            3,
            "tasks/cancel",
            Some(json!({ "taskId": task_id, "_meta": draft_meta() })),
        ),
    )
    .await;
    assert_eq!(cancelled_ack["result"]["resultType"], "complete");
    assert!(cancelled_ack["error"].is_null());

    let after = get_task(&mut svc, 4, &task_id).await;
    assert_eq!(after["result"]["status"], "cancelled");
}

/// A cancelled task's handler is dropped, not left running to a result no
/// one can see — even one that never looks at its cancellation token.
/// A cancelled task's handler has the server's cancellation grace to stop its
/// own way, as a call's handler has.
#[tokio::test(start_paused = true)]
async fn a_cancelled_handler_gets_the_cancellation_grace() {
    let mut svc = dispatcher();
    let created = call_tool(&mut svc, 1, "tidy").await;
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "tasks/cancel",
            Some(json!({ "taskId": task_id, "_meta": draft_meta() })),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        TIDIED.load(Ordering::SeqCst),
        "the handler finished its cleanup"
    );
}

/// One that ignores its token is dropped once the grace runs out.
#[tokio::test]
async fn cancel_drops_the_handler_after_its_grace() {
    let mut svc = configured(
        TasksExtension::new().with_poll_interval_ms(Some(10)),
        turbomcp_server::ServerConfig::new()
            .with_cancellation_grace(Some(Duration::from_millis(50))),
    );
    let created = call_tool(&mut svc, 1, "held").await;
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !HELD_STARTED.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the handler starts");
    assert!(!HELD_DROPPED.load(Ordering::SeqCst));

    call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "tasks/cancel",
            Some(json!({ "taskId": task_id, "_meta": draft_meta() })),
        ),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !HELD_DROPPED.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the cancelled handler is dropped");
}

#[tokio::test]
async fn untasked_tool_runs_synchronously() {
    // Only `echo`/`slow`/`boom` are taskified; an unlisted tool runs normally.
    let mut svc = VersionDispatcher::with_config(
        Tools,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new()
            .with_extension(Arc::new(TasksExtension::new().with_task_tools(["slow"]))),
    );
    let out = call_tool(&mut svc, 1, "echo").await;
    // A normal synchronous CallToolResult — not a task handle.
    assert_eq!(out["result"]["resultType"], "complete");
    assert_eq!(out["result"]["content"][0]["text"], "echoed");
    assert!(out["result"].get("taskId").is_none());
}

#[tokio::test]
async fn non_declaring_client_never_gets_a_task() {
    let mut svc = dispatcher();
    // No clientCapabilities ⇒ the server must run synchronously (SEP-2663).
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "echo", "arguments": {}, "_meta": meta })),
        ),
    )
    .await;
    assert_eq!(out["result"]["resultType"], "complete");
    assert!(out["result"].get("taskId").is_none());
}

/// SEP-2663 graceful degradation at the RPC seam: with the registry at
/// capacity, an eligible `tools/call` declines taskification and runs
/// synchronously — no error, no task handle — until a slot frees up.
#[tokio::test]
async fn at_capacity_the_augmented_call_runs_synchronously() {
    let mut svc = VersionDispatcher::with_config(
        Tools,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(
            TasksExtension::new()
                .with_task_tools(["echo", "slow"])
                .with_capacity(1)
                .with_poll_interval_ms(Some(10)),
        )),
    );

    // Fill the single slot with a long-running task…
    let created = call_tool(&mut svc, 1, "slow").await;
    assert_eq!(created["result"]["resultType"], "task", "got {created}");

    // …then the next eligible call answers inline.
    let out = call_tool(&mut svc, 2, "echo").await;
    assert_eq!(out["result"]["resultType"], "complete", "got {out}");
    assert_eq!(out["result"]["content"][0]["text"], "echoed");
    assert!(out["result"].get("taskId").is_none());
}

#[tokio::test]
async fn another_issuer_cannot_read_update_or_cancel_a_task() {
    let mut svc = dispatcher();
    // Alice as `issuer` (or anonymous), attached the way an authenticating
    // transport attaches her.
    let as_issuer = |issuer: Option<&str>, id: i64, method: &str, mut params: Value| {
        params["_meta"] = draft_meta();
        let request = McpRequest::new(JsonRpcRequest::new(id, method, Some(params)));
        match issuer {
            Some(issuer) => request.with(Identity::bearer(
                "alice",
                json!({ "iss": issuer }).as_object().unwrap().clone(),
            )),
            None => request,
        }
    };
    let created = call(
        &mut svc,
        as_issuer(
            Some("issuer-a"),
            1,
            "tools/call",
            json!({ "name": "slow", "arguments": {} }),
        ),
    )
    .await;
    let task_id = created["result"]["taskId"].as_str().expect("task created");
    for issuer in [Some("issuer-b"), None] {
        for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
            let refused = call(
                &mut svc,
                as_issuer(
                    issuer,
                    2,
                    method,
                    json!({ "taskId": task_id, "inputResponses": {} }),
                ),
            )
            .await;
            assert_eq!(refused["error"]["code"], -32602, "{refused}");
        }
    }
    let owned = call(
        &mut svc,
        as_issuer(
            Some("issuer-a"),
            3,
            "tasks/get",
            json!({ "taskId": task_id }),
        ),
    )
    .await;
    assert_eq!(
        owned["result"]["status"], "working",
        "unauthorized cancellation must have no effect"
    );
    let cancelled = call(
        &mut svc,
        as_issuer(
            Some("issuer-a"),
            4,
            "tasks/cancel",
            json!({ "taskId": task_id }),
        ),
    )
    .await;
    assert!(cancelled["error"].is_null());
}

/// A backend handed to the extension is where its tasks live, under the
/// caller's owner: the same store can front `2025-11-25` sessions too, and
/// neither wire sees the other's tasks.
#[tokio::test]
async fn a_supplied_backend_holds_the_tasks() {
    let store = Arc::new(TaskStore::default());
    let mut svc = VersionDispatcher::with_config(
        Tools,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(
            TasksExtension::new()
                .with_task_tools(["echo"])
                .with_backend(Arc::clone(&store) as Arc<dyn TaskBackend>),
        )),
    );
    let created = call_tool(&mut svc, 1, "echo").await;
    let task_id = created["result"]["taskId"].as_str().expect("a task");
    assert!(store.get(&TaskOwner::Anonymous, task_id).await.is_ok());
    assert_eq!(
        store
            .get(&TaskOwner::Session("a-session".into()), task_id)
            .await,
        Err(TaskError::NotFound)
    );
}

/// A backend shared with `2025-11-25` stores a tool that answered
/// `isError: true` as a `failed` task holding its result, as that revision
/// asks. On this extension the same task is `completed` with the result:
/// SEP-2663 keeps `failed` for JSON-RPC errors, and a tool's own error is
/// part of its result.
#[tokio::test]
async fn a_tool_error_stored_by_2025_11_25_reads_as_completed_with_its_result() {
    let store = Arc::new(TaskStore::default());
    let mut svc = VersionDispatcher::with_config(
        Tools,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(
            TasksExtension::new()
                .with_task_tools(["echo"])
                .with_backend(Arc::clone(&store) as Arc<dyn TaskBackend>),
        )),
    );
    let task = store
        .create(
            &TaskOwner::Anonymous,
            turbomcp_server::NewTask::new(None),
            turbomcp_core::CancellationToken::new(),
        )
        .await
        .expect("a task");
    let tool_said = json!({
        "content": [{ "type": "text", "text": "the disk is full" }],
        "isError": true,
    });
    store
        .complete(
            &task.task_id,
            turbomcp_server::TaskOutcome::failed_result(
                tool_said.clone(),
                Some("the tool reported an error".to_owned()),
            ),
        )
        .await;

    let got = get_task(&mut svc, 1, &task.task_id).await;
    let result = &got["result"];
    assert_eq!(result["status"], "completed", "got {result}");
    assert_eq!(result["result"]["isError"], true, "got {result}");
    assert_eq!(
        result["result"]["content"][0]["text"], "the disk is full",
        "got {result}"
    );
    assert!(
        result.get("error").is_none_or(Value::is_null),
        "got {result}"
    );
}

/// One account's unfetched result stays available on both wires while
/// another fills its byte budget and exceeds its settled task count.
#[tokio::test]
async fn both_task_protocols_preserve_another_accounts_unfetched_result() {
    use turbomcp_core::CancellationToken;
    use turbomcp_server::{LegacySessionAdapter, NewTask, TaskOutcome};
    let store = Arc::new(
        TaskStore::default()
            .with_owner_retention(1)
            .with_owner_max_bytes(128)
            .with_max_total_bytes(160),
    );
    let identity = Identity::bearer("alice", serde_json::Map::new());
    let alice = TaskOwner::principal(identity.principal_key());
    let kept = store
        .create(&alice, NewTask::new(None), CancellationToken::new())
        .await
        .unwrap();
    let result = json!({"content":[{"type":"text","text":"kept"}],"isError":false});
    store
        .complete(&kept.task_id, TaskOutcome::Completed(result.clone()))
        .await;
    let bob = TaskOwner::Principal("bob".into());
    for _ in 0..3 {
        let task = store
            .create(&bob, NewTask::new(None), CancellationToken::new())
            .await
            .unwrap();
        store
            .complete(
                &task.task_id,
                TaskOutcome::Completed(json!("x".repeat(120))),
            )
            .await;
        assert_eq!(
            store.get(&bob, &task.task_id).await.unwrap().status,
            neutral::TaskStatus::Failed
        );
    }
    let mut modern = configured(
        TasksExtension::new().with_backend(store.clone()),
        turbomcp_server::ServerConfig::new().with_task_backend(store),
    );
    let mut legacy = LegacySessionAdapter::new(modern.clone());
    let request = |id, method: &str, params| {
        McpRequest::new(JsonRpcRequest::new(id, method, Some(params))).with(identity.clone())
    };
    legacy.ready().await.unwrap().call(request(1, "initialize", json!({
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"legacy","version":"1"}
    }))).await.unwrap();
    let Some(JsonRpcMessage::Response(response)) = legacy
        .ready()
        .await
        .unwrap()
        .call(request(2, "tasks/result", json!({"taskId":kept.task_id})))
        .await
        .unwrap()
    else {
        panic!("missing legacy result")
    };
    assert_eq!(response.result.unwrap()["content"], result["content"]);
    let response = call(
        &mut modern,
        request(
            3,
            "tasks/get",
            json!({"taskId":kept.task_id,"_meta":draft_meta()}),
        ),
    )
    .await;
    assert_eq!(response["result"]["result"], result);
}
