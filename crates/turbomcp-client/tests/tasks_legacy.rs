//! `call_tool_task` — the client side of core Tasks (`2025-11-25`): the
//! request carries the spec's `task` augmentation, the client polls
//! `tasks/get`, and the outcome comes back via `tasks/result`. The happy path
//! runs against a real `VersionDispatcher` with task support; the terminal
//! and degradation branches run against hand-scripted servers so each is
//! reached deterministically.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use turbomcp_wire_check::{Checked, CheckedTransport};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split};
use turbomcp_client::{CallOptions, Client, ClientBuilder, ClientError, ConnectMode, Detached};
use turbomcp_core::codec::DefaultCodec;
use turbomcp_core::{CancellationToken, Implementation, JsonRpcError, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, InputWaiter, LegacySessionAdapter, ListToolsContext, McpServerCore,
    MethodRouter, NewTask, TaskBackend, TaskError, TaskOutcome, TaskOwner, TaskSnapshot, TaskStore,
    TaskUpdate, VersionDispatcher, WithTools,
};
use turbomcp_service::io::LineTransport;

// ---- against a real server -----------------------------------------------------

#[derive(Clone)]
struct Sleeper;

impl McpServerCore for Sleeper {
    fn server_info(&self) -> Implementation {
        Implementation::new("sleeper", "1.0.0")
    }
}

impl WithTools for Sleeper {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("nap", json!({"type": "object"}))
                .with_task_support(neutral::TaskSupport::Optional),
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        // Long enough that the CreateTaskResult returns while the tool is
        // still running, forcing at least one `working` poll.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        Ok(neutral::CallToolResult::text("well rested"))
    }
}

/// The bundled store with a test-speed suggested poll and a `create` counter,
/// so the test can assert the call actually took the task path.
struct FastPoll {
    inner: TaskStore,
    creates: AtomicUsize,
}

#[async_trait]
impl TaskBackend for FastPoll {
    async fn create(
        &self,
        owner: &TaskOwner,
        task: NewTask,
        cancel: CancellationToken,
    ) -> Result<TaskSnapshot, TaskError> {
        self.creates.fetch_add(1, SeqCst);
        self.inner
            .create(owner, task.with_poll_interval_ms(Some(10)), cancel)
            .await
    }

    async fn complete(&self, task_id: &str, outcome: TaskOutcome) {
        self.inner.complete(task_id, outcome).await;
    }

    async fn update(&self, task_id: &str, update: TaskUpdate) -> Result<bool, TaskError> {
        self.inner.update(task_id, update).await
    }

    async fn get(&self, owner: &TaskOwner, task_id: &str) -> Result<TaskSnapshot, TaskError> {
        self.inner.get(owner, task_id).await
    }

    async fn list(
        &self,
        owner: &TaskOwner,
        cursor: Option<&str>,
        page_size: usize,
    ) -> Result<(Vec<TaskSnapshot>, Option<String>), TaskError> {
        self.inner.list(owner, cursor, page_size).await
    }

    async fn cancel(&self, owner: &TaskOwner, task_id: &str) -> Result<TaskSnapshot, TaskError> {
        self.inner.cancel(owner, task_id).await
    }

    async fn wait_result(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<Result<Value, JsonRpcError>, TaskError> {
        self.inner.wait_result(owner, task_id).await
    }

    async fn request_input(
        &self,
        task_id: &str,
        key: &str,
        request: Value,
    ) -> Result<InputWaiter, TaskError> {
        self.inner.request_input(task_id, key, request).await
    }

    async fn provide_input(
        &self,
        owner: &TaskOwner,
        task_id: &str,
        responses: &Map<String, Value>,
    ) -> Result<bool, TaskError> {
        self.inner.provide_input(owner, task_id, responses).await
    }

    async fn fail_input(
        &self,
        owner: &TaskOwner,
        task_id: &str,
        key: &str,
        error: JsonRpcError,
    ) -> Result<bool, TaskError> {
        self.inner.fail_input(owner, task_id, key, error).await
    }
}

async fn connect_real(tasks: Option<Arc<FastPoll>>) -> Client {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let mut config = turbomcp_server::ServerConfig::new();
    if let Some(backend) = tasks {
        config = config.with_task_backend(backend);
    }
    let dispatcher =
        VersionDispatcher::with_config(Sleeper, MethodRouter::new().with_tools(), config);
    let service = LegacySessionAdapter::new(dispatcher);
    let server_transport = LineTransport::new(BufReader::new(s_rd), s_wr, DefaultCodec);
    tokio::spawn(async move {
        let _ = turbomcp_service::serve(server_transport, Checked::new(service)).await;
    });

    let (c_rd, c_wr) = split(client_io);
    let transport =
        CheckedTransport::new(LineTransport::new(BufReader::new(c_rd), c_wr, DefaultCodec));
    ClientBuilder::new("tasks-legacy", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(transport)
        .await
        .expect("legacy handshake succeeds")
}

fn text_of(result: &neutral::CallToolResult) -> &str {
    match &result.content[0] {
        neutral::Content::Text { text, .. } => text,
        other => panic!("expected text content, got {other:?}"),
    }
}

/// The full round trip against the real dispatcher: `tools/call` + `task` →
/// `CreateTaskResult` → `tasks/get` polling → `tasks/result` — and the result
/// is exactly what the un-augmented call would have produced. A plain
/// `call_tool` never touches the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_augmented_call_round_trips_against_a_real_server() {
    let backend = Arc::new(FastPoll {
        inner: TaskStore::default(),
        creates: AtomicUsize::new(0),
    });
    let client = connect_real(Some(Arc::clone(&backend))).await;

    let result = client
        .call_tool_task("nap", Map::new(), Some(60_000))
        .await
        .expect("task-augmented call settles");
    assert_eq!(text_of(&result), "well rested");
    assert_eq!(backend.creates.load(SeqCst), 1, "took the task path");

    let result = client
        .call_tool("nap")
        .arguments(Map::new())
        .await
        .expect("inline");
    assert_eq!(text_of(&result), "well rested");
    assert_eq!(backend.creates.load(SeqCst), 1, "plain call stays inline");
}

/// A detached call keeps its task; its id is enough to wait on it later, and
/// the typed view reads the `2025-11-25` field names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_task_resumes_from_its_id() {
    let backend = Arc::new(FastPoll {
        inner: TaskStore::default(),
        creates: AtomicUsize::new(0),
    });
    let client = connect_real(Some(Arc::clone(&backend))).await;

    let task = match client
        .call_tool_detached("nap", Map::new(), &CallOptions::new())
        .await
        .expect("tools/call")
    {
        Detached::Task(task) => task,
        Detached::Done(result) => panic!("expected a task, got {result:?}"),
    };
    let info = task.get().await.expect("tasks/get");
    assert_eq!(info.task_id, task.id());
    assert_eq!(
        info.poll_interval,
        Some(std::time::Duration::from_millis(10))
    );
    assert!(info.ttl.is_some());

    let id = task.id().to_owned();
    drop(task);
    let result = client.resume_task(id).wait().await.expect("settles");
    assert_eq!(text_of(&result), "well rested");
    assert_eq!(backend.creates.load(SeqCst), 1);
}

/// A server without Tasks enabled doesn't declare `tasks.requests.tools.call`,
/// so the client MUST NOT augment: `call_tool_task` goes out as a plain call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_task_support_the_augmented_call_degrades_to_inline() {
    let client = connect_real(None).await;
    let result = client
        .call_tool_task("nap", Map::new(), Some(60_000))
        .await
        .expect("inline degradation");
    assert_eq!(text_of(&result), "well rested");
}

// ---- scripted terminal branches --------------------------------------------------

/// Spawn a line-delimited scripted server: `respond(method, frame)` returns
/// `Some({"result": …})` / `Some({"error": …})` to answer. Notifications (no
/// id) are consumed without an answer.
fn spawn_scripted<F>(server_io: tokio::io::DuplexStream, mut respond: F)
where
    F: FnMut(&str, &Value) -> Option<Value> + Send + 'static,
{
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).expect("client sends valid json");
            let Some(method) = frame.get("method").and_then(Value::as_str) else {
                continue;
            };
            let Some(id) = frame.get("id").cloned() else {
                continue;
            };
            if let Some(body) = respond(method, &frame) {
                let mut reply = json!({ "jsonrpc": "2.0", "id": id });
                reply
                    .as_object_mut()
                    .unwrap()
                    .extend(body.as_object().unwrap().clone());
                wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        }
    });
}

fn initialize_ok() -> Value {
    json!({ "result": {
        "protocolVersion": "2025-11-25",
        "capabilities": {
            "tools": {},
            "tasks": { "cancel": {}, "requests": { "tools": { "call": {} } } }
        },
        "serverInfo": { "name": "scripted", "version": "1.0" }
    }})
}

/// `tools/list` naming one tool, `nap`, with the given `taskSupport`.
fn tools_list(task_support: Option<&str>) -> Value {
    let mut tool = json!({ "name": "nap", "inputSchema": { "type": "object" } });
    if let Some(support) = task_support {
        tool["execution"] = json!({ "taskSupport": support });
    }
    json!({ "result": { "tools": [tool] } })
}

fn task_handle(status: &str, ttl: u64) -> Value {
    json!({ "result": { "task": {
        "taskId": "t-1", "status": status,
        "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z",
        "ttl": ttl, "pollInterval": 10
    }}})
}

fn task_state(status: &str) -> Value {
    task_state_with_ttl(status, 60000)
}

fn task_state_with_ttl(status: &str, ttl: u64) -> Value {
    json!({ "result": {
        "taskId": "t-1", "status": status,
        "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z",
        "ttl": ttl, "pollInterval": 10
    }})
}

async fn connect_scripted<F>(respond: F) -> Client
where
    F: FnMut(&str, &Value) -> Option<Value> + Send + 'static,
{
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    spawn_scripted(server_io, respond);
    let (rd, wr) = split(client_io);
    let transport = CheckedTransport::new(LineTransport::new(BufReader::new(rd), wr, DefaultCodec));
    ClientBuilder::new("tasks-scripted", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(transport)
        .await
        .expect("scripted handshake succeeds")
}

/// The wire contract itself: the augmented `tools/call` carries `task.ttl`,
/// `working` keeps polling, and the settled value comes from `tasks/result`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_augmented_call_carries_ttl_and_settles_via_tasks_result() {
    let sent_task = Arc::new(Mutex::new(None::<Value>));
    let sent = Arc::clone(&sent_task);
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_in = Arc::clone(&gets);
    let client = connect_scripted(move |method, frame| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => {
            *sent.lock().unwrap() = frame.get("params").and_then(|p| p.get("task")).cloned();
            Some(task_handle("working", 60000))
        }
        "tasks/get" => Some(match gets_in.fetch_add(1, SeqCst) {
            0 => task_state("working"),
            _ => task_state("completed"),
        }),
        "tasks/result" => Some(json!({ "result": {
            "content": [ { "type": "text", "text": "task-done" } ]
        }})),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    let result = client
        .call_tool_task("nap", Map::new(), Some(45_000))
        .await
        .expect("drives to completion");
    match &result.content[0] {
        neutral::Content::Text { text, .. } => assert_eq!(text, "task-done"),
        other => panic!("expected text, got {other:?}"),
    }
    assert_eq!(
        sent_task.lock().unwrap().take(),
        Some(json!({ "ttl": 45000 })),
        "the request carried the task augmentation"
    );
    assert_eq!(gets.load(SeqCst), 2, "polled through working to completed");
}

/// A `failed` task surfaces the underlying call's JSON-RPC error verbatim —
/// `tasks/result` answers it, and it propagates as `ClientError::Rpc`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_task_surfaces_the_underlying_rpc_error() {
    let client = connect_scripted(|method, _| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("working", 60000)),
        "tasks/get" => Some(task_state("failed")),
        "tasks/result" => Some(json!({ "error": { "code": -32050, "message": "boom" } })),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    match client.call_tool_task("nap", Map::new(), None).await {
        Err(ClientError::Rpc(e)) => {
            assert_eq!(e.code, -32050);
            assert_eq!(e.message, "boom");
        }
        other => panic!("expected the task's error, got {other:?}"),
    }
}

/// A task that lands `cancelled` (e.g. another connection cancelled it) is a
/// typed cancellation — there is no result to retrieve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_task_is_typed() {
    let client = connect_scripted(|method, _| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("cancelled", 60000)),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    match client.call_tool_task("nap", Map::new(), None).await {
        Err(ClientError::TaskCancelled { task_id }) => {
            assert_eq!(task_id, "t-1");
        }
        other => panic!("expected a typed cancellation, got {other:?}"),
    }
}

/// The server-reported `ttl` is the polling backstop: a task that never
/// leaves `working` times out rather than polling forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reported_ttl_bounds_polling() {
    let client = connect_scripted(|method, _| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("working", 30)),
        "tasks/get" => Some(task_state_with_ttl("working", 30)),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    match client.call_tool_task("nap", Map::new(), None).await {
        Err(ClientError::Timeout) => {}
        other => panic!("expected a ttl timeout, got {other:?}"),
    }
}

/// "The value of `ttlMs` MAY change over the lifetime of a task": the backstop
/// follows the latest one. A deadline fixed at the first answer gave up on a
/// task the server had just extended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_extended_ttl_extends_the_backstop() {
    let gets = Arc::new(AtomicUsize::new(0));
    let gets_in = Arc::clone(&gets);
    let client = connect_scripted(move |method, _| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("working", 30)),
        // Polled every 10 ms: well past the first TTL before it completes.
        "tasks/get" => Some(match gets_in.fetch_add(1, SeqCst) {
            0..8 => task_state_with_ttl("working", 60000),
            _ => task_state("completed"),
        }),
        "tasks/result" => Some(json!({ "result": {
            "content": [ { "type": "text", "text": "extended" } ]
        }})),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    let result = client
        .call_tool_task("nap", Map::new(), None)
        .await
        .expect("the extended TTL kept it alive");
    match &result.content[0] {
        neutral::Content::Text { text, .. } => assert_eq!(text, "extended"),
        other => panic!("expected text, got {other:?}"),
    }
}

/// Robustness: a spec-violating server that answers a *plain* `tools/call`
/// with a `CreateTaskResult` is still driven to the final result (be liberal
/// in what we accept), and the plain call sent no `task` field.
///
/// (`nap` is `optional` here, so a plain `call_tool` has no reason to
/// augment.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsolicited_task_handle_is_still_driven() {
    let sent_task = Arc::new(Mutex::new(Some(json!("sentinel"))));
    let sent = Arc::clone(&sent_task);
    let client = connect_scripted(move |method, frame| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => {
            *sent.lock().unwrap() = frame.get("params").and_then(|p| p.get("task")).cloned();
            Some(task_handle("working", 60000))
        }
        "tasks/get" => Some(task_state("completed")),
        "tasks/result" => Some(json!({ "result": {
            "content": [ { "type": "text", "text": "surprise" } ]
        }})),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    let result = client
        .call_tool("nap")
        .arguments(Map::new())
        .await
        .expect("driven anyway");
    match &result.content[0] {
        neutral::Content::Text { text, .. } => assert_eq!(text, "surprise"),
        other => panic!("expected text, got {other:?}"),
    }
    assert_eq!(sent_task.lock().unwrap().take(), None, "no task field sent");
}

// ---- tool-level negotiation (§Tool-Level Negotiation) -----------------------------

/// The `task` field of each `tools/call`, in order.
type SentTasks = Arc<Mutex<Vec<Option<Value>>>>;

/// Records the `task` field of every `tools/call`, answering inline.
fn recording_inline(
    task_support: Option<&'static str>,
    capabilities: Value,
) -> (
    SentTasks,
    impl FnMut(&str, &Value) -> Option<Value> + Send + 'static,
) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&sent);
    let respond = move |method: &str, frame: &Value| match method {
        "initialize" => Some(json!({ "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": capabilities.clone(),
            "serverInfo": { "name": "scripted", "version": "1.0" }
        }})),
        "tools/list" => Some(tools_list(task_support)),
        "tools/call" => {
            record
                .lock()
                .unwrap()
                .push(frame["params"].get("task").cloned());
            Some(json!({ "result": { "content": [ { "type": "text", "text": "inline" } ] } }))
        }
        other => panic!("unexpected method: {other}"),
    };
    (sent, respond)
}

fn tasks_capable() -> Value {
    initialize_ok()["result"]["capabilities"].clone()
}

/// "If `execution.taskSupport` is not present or `forbidden`, clients MUST
/// NOT attempt to invoke the tool as a task." The client learns the tool's
/// support by listing (it hadn't yet) and sends the call plain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_without_task_support_is_never_augmented() {
    for support in [None, Some("forbidden")] {
        let (sent, respond) = recording_inline(support, tasks_capable());
        let client = connect_scripted(respond).await;
        client
            .call_tool_task("nap", Map::new(), Some(1_000))
            .await
            .expect("plain call");
        assert_eq!(*sent.lock().unwrap(), vec![None], "{support:?}");
    }
}

/// A tool the server doesn't list is looked up by listing once per catalog
/// change: listing again on every call cost a whole catalog each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unlisted_tool_is_listed_for_once() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let (sent, mut respond) = recording_inline(Some("optional"), tasks_capable());
    let lists = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&lists);
    let client = connect_scripted(move |method, frame| {
        if method == "tools/list" {
            counted.fetch_add(1, SeqCst);
        }
        respond(method, frame)
    })
    .await;
    for _ in 0..3 {
        client
            .call_tool_task("ghost", Map::new(), None)
            .await
            .expect("plain call");
    }
    assert_eq!(lists.load(SeqCst), 1);
    assert_eq!(*sent.lock().unwrap(), vec![None, None, None]);
}

/// "If `execution.taskSupport` is `required`, clients MUST invoke the tool as
/// a task", even through plain `call_tool`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_tool_is_always_augmented() {
    let (sent, respond) = recording_inline(Some("required"), tasks_capable());
    let client = connect_scripted(respond).await;
    client
        .call_tool("nap")
        .arguments(Map::new())
        .await
        .expect("call");
    assert_eq!(*sent.lock().unwrap(), vec![Some(json!({}))]);
}

/// "If a server's capabilities do not include `tasks.requests.tools.call`,
/// then clients MUST NOT attempt to use task augmentation on that server's
/// tools, regardless of the `execution.taskSupport` value." Nor does the
/// client list tools to find out: the capability already settled it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_capability_nothing_is_augmented() {
    let capabilities = json!({ "tools": {}, "tasks": { "cancel": {} } });
    let (sent, mut respond) = recording_inline(Some("required"), capabilities);
    let client = connect_scripted(move |method, frame| {
        assert_ne!(method, "tools/list", "no listing needed");
        respond(method, frame)
    })
    .await;
    client
        .call_tool_task("nap", Map::new(), None)
        .await
        .expect("plain call");
    assert_eq!(*sent.lock().unwrap(), vec![None]);
}

/// `input_required` → the client calls `tasks/result` straight away ("the
/// requestor SHOULD preemptively call `tasks/result`"), and that answer
/// settles the call without waiting for another poll to say `completed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_required_calls_tasks_result_early() {
    let client = connect_scripted(|method, _| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("working", 60000)),
        // Never terminal: only an early `tasks/result` can finish this call.
        "tasks/get" => Some(task_state("input_required")),
        "tasks/result" => Some(json!({ "result": {
            "content": [ { "type": "text", "text": "answered" } ]
        }})),
        other => panic!("unexpected method: {other}"),
    })
    .await;

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.call_tool_task("nap", Map::new(), None),
    )
    .await
    .expect("settles without a completed poll")
    .expect("result");
    assert_eq!(text_of(&result), "answered");
}

/// Abandoning a task-augmented call sends `tasks/cancel`: the spec rules out
/// `notifications/cancelled` for these, so without it the server runs the
/// task to its TTL for nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_task_call_cancels_the_task() {
    let (polled_tx, polled_rx) = tokio::sync::oneshot::channel::<()>();
    let polled_tx = Mutex::new(Some(polled_tx));
    let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel::<Value>();
    let cancelled_tx = Mutex::new(Some(cancelled_tx));
    let client = connect_scripted(move |method, frame| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("working", 60000)),
        "tasks/get" => {
            if let Some(tx) = polled_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Some(task_state("working"))
        }
        "tasks/cancel" => {
            if let Some(tx) = cancelled_tx.lock().unwrap().take() {
                let _ = tx.send(frame["params"]["taskId"].clone());
            }
            Some(task_state("cancelled"))
        }
        other => panic!("unexpected method: {other}"),
    })
    .await;

    // Dropped once the client holds the task (it's polling it), however
    // long the handshake and the call took to get there.
    tokio::select! {
        _ = client.call_tool_task("nap", Map::new(), None) => {
            panic!("the task is still working");
        }
        polled = polled_rx => polled.expect("the client polls the task"),
    }
    let task_id = tokio::time::timeout(std::time::Duration::from_secs(5), cancelled_rx)
        .await
        .expect("tasks/cancel sent")
        .expect("recorded");
    assert_eq!(task_id, "t-1");
}

/// [`connect_scripted`] with a short request timeout.
async fn connect_impatient<F>(respond: F) -> Client
where
    F: FnMut(&str, &Value) -> Option<Value> + Send + 'static,
{
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    spawn_scripted(server_io, respond);
    let (rd, wr) = split(client_io);
    let transport = CheckedTransport::new(LineTransport::new(BufReader::new(rd), wr, DefaultCodec));
    ClientBuilder::new("tasks-scripted", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_timeout(std::time::Duration::from_millis(300))
        .connect(transport)
        .await
        .expect("scripted handshake succeeds")
}

/// One `tasks/get` that times out is a hiccup, not the end of the task: the
/// client polls again and the task finishes. It used to give up with
/// `Timeout` and send `tasks/cancel` for a task that was doing fine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_poll_that_times_out_does_not_cancel_the_task() {
    let gets = Arc::new(AtomicUsize::new(0));
    let cancels = Arc::new(AtomicUsize::new(0));
    let (gets_in, cancels_in) = (Arc::clone(&gets), Arc::clone(&cancels));
    let client = connect_impatient(move |method, _frame| match method {
        "initialize" => Some(initialize_ok()),
        "tools/list" => Some(tools_list(Some("optional"))),
        "tools/call" => Some(task_handle("working", 60000)),
        "tasks/get" => match gets_in.fetch_add(1, SeqCst) {
            // Silent: the client's request timeout runs out.
            0 => None,
            _ => Some(task_state("completed")),
        },
        "tasks/result" => Some(json!({ "result": {
            "content": [ { "type": "text", "text": "task-done" } ]
        }})),
        "tasks/cancel" => {
            cancels_in.fetch_add(1, SeqCst);
            Some(task_state("cancelled"))
        }
        other => panic!("unexpected method: {other}"),
    })
    .await;

    let result = client
        .call_tool_task("nap", Map::new(), None)
        .await
        .expect("the task finishes despite one slow poll");
    assert_eq!(text_of(&result), "task-done");
    assert_eq!(gets.load(SeqCst), 2, "the timed-out poll was tried again");
    assert_eq!(cancels.load(SeqCst), 0, "the task was never cancelled");
}

/// A caller that gives up after its task-augmented `tools/call` went out,
/// but before the answer naming the task arrived, still cancels the task:
/// `notifications/cancelled` is forbidden for such a request, so the client
/// waits for the task's id and sends `tasks/cancel`. It used to cancel
/// nothing, and the task ran to its TTL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_dropped_before_its_task_is_named_still_cancels_it() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let cancelled = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&cancelled);
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).expect("valid json");
            let body = match frame.get("method").and_then(Value::as_str) {
                Some("initialize") => initialize_ok(),
                Some("tools/list") => tools_list(Some("optional")),
                Some("tools/call") => {
                    // Slower than the caller's patience.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    task_handle("working", 60000)
                }
                Some("tasks/cancel") => {
                    seen.lock().unwrap().push(frame["params"]["taskId"].clone());
                    task_state("cancelled")
                }
                _ => continue,
            };
            let Some(id) = frame.get("id").cloned() else {
                continue;
            };
            let mut reply = json!({ "jsonrpc": "2.0", "id": id });
            reply
                .as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        }
    });
    let (rd, wr) = split(client_io);
    let client = ClientBuilder::new("tasks-scripted", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(CheckedTransport::new(LineTransport::new(
            BufReader::new(rd),
            wr,
            DefaultCodec,
        )))
        .await
        .expect("scripted handshake succeeds");
    client.list_all_tools().await.unwrap();

    let gave_up = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        client.call_tool_task("nap", Map::new(), None),
    )
    .await;
    assert!(gave_up.is_err(), "the caller gave up first");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while cancelled.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(*cancelled.lock().unwrap(), vec![json!("t-1")]);
}
