//! Core Tasks (2025-11-25) integration: task-augmented `tools/call`,
//! `tasks/get|list|cancel|result`, capability advertisement, and the
//! disabled-Tasks fallback — through the [`LegacySessionAdapter`] exactly as a
//! byte-pipe client would drive it.

use std::sync::Arc;
use turbomcp_wire_check::Checked;

use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tower::{Service, ServiceExt};
use turbomcp_core::{Implementation, JsonRpcMessage, JsonRpcRequest, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, LegacySessionAdapter, ListToolsContext, McpServerCore, ServerBuilder,
    VersionDispatcher, WithTools,
};

/// A server whose `gated` tool blocks until the test releases a permit —
/// letting tests observe tasks in `working` status deterministically.
#[derive(Clone)]
struct Gated {
    gate: Arc<Semaphore>,
    /// How many calls were dropped (stopped) before they finished.
    stopped: Arc<std::sync::atomic::AtomicUsize>,
    /// How many `unwinds` calls finished their cleanup after a cancel.
    unwound: Arc<std::sync::atomic::AtomicUsize>,
}

impl Gated {
    fn new() -> Self {
        Self {
            gate: Arc::new(Semaphore::new(0)),
            stopped: Arc::default(),
            unwound: Arc::default(),
        }
    }
}

/// Counts a call that is dropped before it finishes.
struct StopGuard(Arc<std::sync::atomic::AtomicUsize>, bool);

impl Drop for StopGuard {
    fn drop(&mut self) {
        if !self.1 {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl McpServerCore for Gated {
    fn server_info(&self) -> Implementation {
        Implementation::new("gated", "1.0.0")
    }
}

impl WithTools for Gated {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        // Each opts in: a tool that says nothing is `forbidden` by default.
        let optional = neutral::TaskSupport::Optional;
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("fails", json!({"type":"object"})).with_task_support(optional),
            neutral::Tool::new("gated", json!({"type": "object", "properties": {}}))
                .with_task_support(optional),
            neutral::Tool::new("reports", json!({"type": "object"})).with_task_support(optional),
            neutral::Tool::new("unwinds", json!({"type": "object"})).with_task_support(optional),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        if params.name == "fails" {
            return Err(turbomcp_core::McpError::internal("tool exploded"));
        }
        if params.name == "unwinds" {
            // Waits for its cancel, then takes 400 ms to clean up.
            ctx.base.cancellation.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            self.unwound
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Ok(neutral::CallToolResult::text("cleaned up"));
        }
        if params.name == "reports" {
            ctx.progress.report(1.0, Some(4.0), Some("indexing")).await;
            ctx.task
                .set_poll_interval(std::time::Duration::from_millis(250))
                .await;
        }
        let mut guard = StopGuard(Arc::clone(&self.stopped), false);
        let _permit = self.gate.acquire().await.expect("gate open");
        guard.1 = true;
        Ok(neutral::CallToolResult::text("gate passed"))
    }
}

type Svc = Checked<LegacySessionAdapter<VersionDispatcher<Gated>>>;

fn tasked(server: &Gated) -> Svc {
    tasked_with(server, |builder| builder)
}

fn tasked_with(
    server: &Gated,
    configure: impl FnOnce(ServerBuilder<Gated>) -> ServerBuilder<Gated>,
) -> Svc {
    Checked::new(LegacySessionAdapter::new(
        configure(ServerBuilder::new(server.clone()).with_tools().with_tasks()).build(),
    ))
}

async fn raw(svc: &mut Svc, req: JsonRpcRequest) -> turbomcp_core::JsonRpcResponse {
    let out = svc
        .ready()
        .await
        .expect("ready")
        .call(req.into())
        .await
        .expect("call");
    match out {
        Some(JsonRpcMessage::Response(r)) => r,
        other => panic!("expected response, got {other:?}"),
    }
}

async fn ok(svc: &mut Svc, req: JsonRpcRequest) -> Value {
    let r = raw(svc, req).await;
    assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
    r.result.expect("result")
}

async fn initialize(svc: &mut Svc) -> Value {
    ok(
        svc,
        JsonRpcRequest::new(
            0,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "task-client", "version": "1" },
            })),
        ),
    )
    .await
}

#[tokio::test]
async fn initialize_advertises_tasks_capability_and_tools_list_marks_optional() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let init = initialize(&mut svc).await;
    assert_eq!(init["capabilities"]["tasks"]["list"], json!({}));
    assert_eq!(init["capabilities"]["tasks"]["cancel"], json!({}));
    assert_eq!(
        init["capabilities"]["tasks"]["requests"]["tools"]["call"],
        json!({})
    );

    let list = ok(&mut svc, JsonRpcRequest::new(1, "tools/list", None)).await;
    assert_eq!(list["tools"][0]["execution"]["taskSupport"], "optional");
}

#[tokio::test]
async fn task_augmented_call_polls_to_completion() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;

    // Augmented call answers immediately with a working task.
    let created = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": { "ttl": 60000 } })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    assert_eq!(created["task"]["status"], "working");
    assert_eq!(created["task"]["ttl"], 60000);
    assert!(created["task"]["createdAt"].as_str().unwrap().contains('T'));

    // Still working while the gate is shut.
    let got = ok(
        &mut svc,
        JsonRpcRequest::new(2, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(got["status"], "working");
    assert!(got["pollInterval"].as_i64().unwrap() > 0);

    // tasks/list sees it too.
    let listed = ok(&mut svc, JsonRpcRequest::new(3, "tasks/list", None)).await;
    assert_eq!(listed["tasks"][0]["taskId"], task_id.as_str());
    // "Invalid or nonexistent cursor in `tasks/list`: `-32602`": one it
    // never issued, or one that isn't a string, rather than a first page.
    for cursor in [json!("bogus"), json!(format!("1:{task_id}")), json!(42)] {
        let r = raw(
            &mut svc,
            JsonRpcRequest::new(3, "tasks/list", Some(json!({ "cursor": cursor }))),
        )
        .await;
        assert_eq!(r.error.expect("refused").code, -32602, "{cursor}");
    }

    // tasks/result blocks until the tool finishes.
    let waiter = {
        let mut svc = svc.clone();
        let task_id = task_id.clone();
        tokio::spawn(async move {
            ok(
                &mut svc,
                JsonRpcRequest::new(4, "tasks/result", Some(json!({ "taskId": task_id }))),
            )
            .await
        })
    };
    tokio::task::yield_now().await;
    server.gate.add_permits(1);

    let result = waiter.await.expect("waiter");
    assert_eq!(result["content"][0]["text"], "gate passed");
    assert_eq!(result["isError"], false);

    let done = ok(
        &mut svc,
        JsonRpcRequest::new(5, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(done["status"], "completed");
}

#[tokio::test]
async fn cancel_transitions_and_terminal_cancel_is_rejected() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;

    let created = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": {} })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().unwrap().to_owned();

    let cancelled = ok(
        &mut svc,
        JsonRpcRequest::new(2, "tasks/cancel", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(cancelled["status"], "cancelled");

    // tasks/result on a cancelled task: the underlying request never finished.
    let r = raw(
        &mut svc,
        JsonRpcRequest::new(3, "tasks/result", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(r.error.expect("cancelled outcome").code, -32010);

    // Cancelling a terminal task → -32602 (spec §Error Handling).
    let r = raw(
        &mut svc,
        JsonRpcRequest::new(4, "tasks/cancel", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(r.error.expect("terminal cancel").code, -32602);

    // Late completion must not resurrect the task.
    server.gate.add_permits(1);
    tokio::task::yield_now().await;
    let got = ok(
        &mut svc,
        JsonRpcRequest::new(5, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(got["status"], "cancelled");
}

/// Start an `unwinds` task, cancel it, and say how many handlers finished
/// their cleanup a second later.
async fn cleanups_after_cancel(svc: &mut Svc, server: &Gated) -> usize {
    let _ = initialize(svc).await;
    let created = ok(
        svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "unwinds", "task": {} })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().unwrap().to_owned();
    let cancelled = ok(
        svc,
        JsonRpcRequest::new(2, "tasks/cancel", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(cancelled["status"], "cancelled");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    server.unwound.load(std::sync::atomic::Ordering::SeqCst)
}

/// A cancelled task's handler has the server's cancellation grace to stop its
/// own way, as a call's handler has, and is dropped once it runs out.
#[tokio::test(start_paused = true)]
async fn a_cancelled_tasks_handler_gets_the_cancellation_grace() {
    let server = Gated::new();
    assert_eq!(
        cleanups_after_cancel(&mut tasked(&server), &server).await,
        1
    );

    let server = Gated::new();
    let mut svc = tasked_with(&server, |builder| {
        builder.with_cancellation_grace(Some(std::time::Duration::from_millis(100)))
    });
    assert_eq!(cleanups_after_cancel(&mut svc, &server).await, 0);

    let server = Gated::new();
    let mut svc = tasked_with(&server, |builder| {
        builder.with_cancellation(turbomcp_server::Cancellation::Abort)
    });
    assert_eq!(cleanups_after_cancel(&mut svc, &server).await, 0);
}

#[tokio::test]
async fn failed_tool_reports_failed_status_and_error_result() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;

    let created = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "fails", "task": {} })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().unwrap().to_owned();

    // The result is the JSON-RPC error the underlying call would have raised
    // (internal errors are masked by default on the wire).
    let r = raw(
        &mut svc,
        JsonRpcRequest::new(2, "tasks/result", Some(json!({ "taskId": task_id }))),
    )
    .await;
    let err = r.error.expect("failed task error");
    assert_eq!(err.code, turbomcp_core::codes::INTERNAL_ERROR);
    assert!(
        err.message.starts_with("internal error (ref: "),
        "unexpected error message: {}",
        err.message
    );
    assert!(!err.message.contains("tool exploded"));

    let got = ok(
        &mut svc,
        JsonRpcRequest::new(3, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(got["status"], "failed");
    assert!(
        got["statusMessage"]
            .as_str()
            .unwrap()
            .starts_with("internal error (ref: ")
    );
}

#[tokio::test]
async fn unknown_task_id_is_invalid_params() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;
    for method in ["tasks/get", "tasks/cancel", "tasks/result"] {
        let r = raw(
            &mut svc,
            JsonRpcRequest::new(1, method, Some(json!({ "taskId": "no-such-task" }))),
        )
        .await;
        assert_eq!(r.error.expect("unknown id").code, -32602, "{method}");
    }
}

#[tokio::test]
async fn tasks_disabled_ignores_augmentation_and_hides_methods() {
    let server = Gated::new();
    // No `.with_tasks()`.
    let mut svc = Checked::new(LegacySessionAdapter::new(
        ServerBuilder::new(server.clone()).with_tools().build(),
    ));
    let init = initialize(&mut svc).await;
    assert!(init["capabilities"].get("tasks").is_none());

    // Augmentation is ignored; the call processes normally (spec §Task
    // Support and Handling). Open the gate first since the call is now
    // synchronous.
    server.gate.add_permits(1);
    let result = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": {} })),
        ),
    )
    .await;
    assert_eq!(result["content"][0]["text"], "gate passed");
    assert!(result.get("task").is_none());

    // tasks/* methods don't exist on this server.
    let r = raw(&mut svc, JsonRpcRequest::new(2, "tasks/list", None)).await;
    assert_eq!(r.error.expect("no tasks").code, -32601);
}

#[tokio::test]
async fn tasks_methods_absent_on_the_modern_path() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    // Draft request, no initialize: tasks are an extension there.
    let r = raw(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tasks/list",
            Some(json!({
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                }
            })),
        ),
    )
    .await;
    assert_eq!(r.error.expect("modern tasks hidden").code, -32601);
}

#[tokio::test]
async fn malformed_task_augmentation_is_invalid_params() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;
    let r = raw(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": "not-an-object" })),
        ),
    )
    .await;
    assert_eq!(r.error.expect("bad augmentation").code, -32602);
}

/// `tasks/result` "MUST include this metadata in its response, as the result
/// structure itself does not contain the task ID."
#[tokio::test]
async fn tasks_result_names_its_task_in_meta() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;
    let created = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": {} })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().unwrap().to_owned();
    server.gate.add_permits(1);
    let result = ok(
        &mut svc,
        JsonRpcRequest::new(2, "tasks/result", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/related-task"]["taskId"],
        json!(task_id)
    );
    assert_eq!(result["content"][0]["text"], "gate passed");
}

/// Tools that declare their own task support, plus one that doesn't.
#[derive(Clone)]
struct Declared;

impl McpServerCore for Declared {
    fn server_info(&self) -> Implementation {
        Implementation::new("declared", "1.0.0")
    }
}

impl WithTools for Declared {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let tool = |name| neutral::Tool::new(name, json!({ "type": "object" }));
        Ok(neutral::ListToolsResult::new(vec![
            tool("must").with_task_support(neutral::TaskSupport::Required),
            tool("may").with_task_support(neutral::TaskSupport::Optional),
            tool("plain"),
            tool("reports_error").with_task_support(neutral::TaskSupport::Optional),
            tool("panics").with_task_support(neutral::TaskSupport::Optional),
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        match params.name.as_str() {
            "reports_error" => Ok(neutral::CallToolResult::error("the upstream said no")),
            "panics" => panic!("handler bug"),
            _ => Ok(neutral::CallToolResult::text("ran")),
        }
    }
}

type DeclaredSvc = LegacySessionAdapter<VersionDispatcher<Declared>>;

async fn declared() -> DeclaredSvc {
    let mut svc = LegacySessionAdapter::new(
        ServerBuilder::new(Declared)
            .with_tools()
            .with_tasks()
            .build(),
    );
    let init = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(
                0,
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "t", "version": "1" },
                })),
            )
            .into(),
        )
        .await
        .unwrap();
    assert!(matches!(init, Some(JsonRpcMessage::Response(ref r)) if r.error.is_none()));
    svc
}

async fn answer(svc: &mut DeclaredSvc, req: JsonRpcRequest) -> turbomcp_core::JsonRpcResponse {
    match svc.ready().await.unwrap().call(req.into()).await.unwrap() {
        Some(JsonRpcMessage::Response(r)) => r,
        other => panic!("expected a response, got {other:?}"),
    }
}

/// tasks.mdx §Tool-Level Negotiation: a `required` tool called without a task
/// MUST get `-32601`, and a `forbidden` one called as a task SHOULD. By
/// default an undeclared tool is `forbidden`, as `tools/list` says.
#[tokio::test]
async fn task_support_is_enforced_as_advertised() {
    let mut svc = declared().await;
    let list = answer(&mut svc, JsonRpcRequest::new(1, "tools/list", None)).await;
    let support: Vec<_> = list.result.unwrap()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["execution"]["taskSupport"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(support[..3], ["required", "optional", "forbidden"]);

    let call = |id, name: &str, task: bool| {
        let mut params = json!({ "name": name });
        if task {
            params["task"] = json!({});
        }
        JsonRpcRequest::new(id, "tools/call", Some(params))
    };
    let must_plain = answer(&mut svc, call(2, "must", false)).await;
    assert_eq!(
        must_plain.error.expect("required needs a task").code,
        -32601
    );
    let plain_task = answer(&mut svc, call(3, "plain", true)).await;
    assert_eq!(
        plain_task.error.expect("forbidden refuses a task").code,
        -32601
    );

    assert!(
        answer(&mut svc, call(4, "must", true))
            .await
            .error
            .is_none()
    );
    assert!(answer(&mut svc, call(5, "may", true)).await.error.is_none());
    assert!(
        answer(&mut svc, call(6, "may", false))
            .await
            .error
            .is_none()
    );
    assert!(
        answer(&mut svc, call(7, "plain", false))
            .await
            .error
            .is_none()
    );
}

async fn run_task(svc: &mut DeclaredSvc, name: &str) -> (Value, turbomcp_core::JsonRpcResponse) {
    let created = answer(
        svc,
        JsonRpcRequest::new(1, "tools/call", Some(json!({ "name": name, "task": {} }))),
    )
    .await;
    let task_id = created.result.expect("task created")["task"]["taskId"]
        .as_str()
        .unwrap()
        .to_owned();
    let result = answer(
        svc,
        JsonRpcRequest::new(2, "tasks/result", Some(json!({ "taskId": task_id }))),
    )
    .await;
    let got = answer(
        svc,
        JsonRpcRequest::new(3, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    (got.result.expect("tasks/get"), result)
}

/// "When the tool result has `isError` set to `true`, the task should reach
/// `failed` status" — and `tasks/result` still returns that exact result.
#[tokio::test]
async fn a_tool_error_fails_the_task_and_still_returns_its_result() {
    let mut svc = declared().await;
    let (task, result) = run_task(&mut svc, "reports_error").await;
    assert_eq!(task["status"], "failed");
    let result = result
        .result
        .expect("the tool's result, not a JSON-RPC error");
    assert_eq!(result["isError"], true);
}

/// A panicking task handler used to leave the task `working` until its TTL,
/// with `tasks/result` blocked the whole time.
#[tokio::test]
async fn a_panicking_task_handler_fails_the_task() {
    let mut svc = declared().await;
    let (task, result) = run_task(&mut svc, "panics").await;
    assert_eq!(task["status"], "failed");
    assert_eq!(result.error.expect("the panic's error").code, -32603);
}

/// A task's work reports on itself: `ctx.progress` becomes its
/// `statusMessage`, and `ctx.task` changes the polling interval it suggests.
#[tokio::test]
async fn a_task_reports_progress_into_its_status() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let _ = initialize(&mut svc).await;
    let created = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": "reports",
                "task": {},
                "_meta": { "progressToken": "p1" },
            })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().expect("task").to_owned();

    let mut got = Value::Null;
    for i in 0..500 {
        got = ok(
            &mut svc,
            JsonRpcRequest::new(10 + i, "tasks/get", Some(json!({ "taskId": task_id }))),
        )
        .await;
        if got["pollInterval"] == 250 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(got["status"], "working", "{got}");
    assert_eq!(got["statusMessage"], "indexing", "{got}");
    assert_eq!(got["pollInterval"], 250, "{got}");

    server.gate.add_permits(1);
    let result = ok(
        &mut svc,
        JsonRpcRequest::new(2, "tasks/result", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(result["content"][0]["text"], "gate passed");
}

/// A task still running at its TTL is stopped then, with no one polling the
/// store: its work is dropped, and the record reads `failed`.
#[tokio::test]
async fn a_task_is_stopped_at_its_ttl_without_being_polled() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    initialize(&mut svc).await;
    let created = ok(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": { "ttl": 100 } })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().unwrap().to_owned();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while server.stopped.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the work was stopped at its TTL");
    let got = ok(
        &mut svc,
        JsonRpcRequest::new(2, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(got["status"], "failed", "{got}");
}

/// Send `req` on `svc` as the authenticated `alice`.
async fn as_alice(svc: &mut Svc, req: JsonRpcRequest) -> Value {
    let identity = turbomcp_core::Identity::bearer("alice", serde_json::Map::new());
    let request = turbomcp_core::McpRequest::new(req).with(identity);
    match svc.ready().await.unwrap().call(request).await.unwrap() {
        Some(JsonRpcMessage::Response(r)) => {
            assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
            r.result.unwrap()
        }
        other => panic!("expected a response, got {other:?}"),
    }
}

/// Tasks belong to the authorization context, not the connection: what an
/// authenticated caller created in one session is there in the next, as the
/// spec's "disconnect, come back for the result" pattern needs.
#[tokio::test]
async fn an_authenticated_callers_tasks_outlive_its_session() {
    let server = Gated::new();
    let dispatcher = ServerBuilder::new(server.clone())
        .with_tools()
        .with_tasks()
        .build();
    let mut first = Checked::new(LegacySessionAdapter::new(dispatcher.clone()));
    let mut second = Checked::new(LegacySessionAdapter::new(dispatcher));
    let init = || {
        JsonRpcRequest::new(
            0,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "t", "version": "1" },
            })),
        )
    };
    as_alice(&mut first, init()).await;
    let created = as_alice(
        &mut first,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": {} })),
        ),
    )
    .await;
    let task_id = created["task"]["taskId"].as_str().unwrap().to_owned();

    as_alice(&mut second, init()).await;
    let got = as_alice(
        &mut second,
        JsonRpcRequest::new(2, "tasks/get", Some(json!({ "taskId": task_id }))),
    )
    .await;
    assert_eq!(got["taskId"], task_id);
    server.gate.add_permits(1);
}

/// A task's requestor hears its status change ("receivers MAY send
/// `notifications/tasks/status`"), without the related-task `_meta` that
/// notification SHOULD NOT carry.
#[tokio::test]
async fn a_finished_task_announces_its_status() {
    let server = Gated::new();
    let mut svc = tasked(&server);
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let peer = turbomcp_service::Peer::new("status-conn", &tx);
    let on = |req: JsonRpcRequest| {
        turbomcp_core::McpRequest::new(req)
            .with(peer.id().clone())
            .with(peer.clone())
    };
    let init = JsonRpcRequest::new(
        0,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "t", "version": "1" },
        })),
    );
    svc.ready().await.unwrap().call(on(init)).await.unwrap();
    let created = svc
        .ready()
        .await
        .unwrap()
        .call(on(JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "gated", "task": {} })),
        )))
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(created)) = created else {
        panic!("expected CreateTaskResult")
    };
    let task_id = created.result.unwrap()["task"]["taskId"].clone();

    server.gate.add_permits(1);
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("stream open") {
                JsonRpcMessage::Notification(n) if n.method == "notifications/tasks/status" => {
                    let params = n.params.unwrap();
                    if params["status"] == "completed" {
                        break params;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("completed status announced");
    assert_eq!(status["taskId"], task_id);
    assert!(status.get("_meta").is_none(), "{status}");
}
