//! A deferred task (`#[tool(task, defer_task)]`, SEP-2663's MRTR-then-task
//! composition): the call gathers input over synchronous MRTR rounds, and
//! becomes a task only when its handler calls `ctx.task.start()`. Input it
//! asks for after that goes through the task.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tower::{Service, ServiceExt};
use turbomcp_core::{Implementation, JsonRpcMessage, JsonRpcRequest, McpResult};
use turbomcp_ext_tasks::{EXTENSION_ID, TasksExtension};
use turbomcp_protocol::neutral::{self, TaskSupport};
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};

#[derive(Clone)]
struct Booking;

impl McpServerCore for Booking {
    fn server_info(&self) -> Implementation {
        Implementation::new("booking", "1.0.0")
    }
}

fn form(message: &str, field: &str) -> neutral::ElicitParams {
    neutral::ElicitParams::new(
        message,
        json!({ "type": "object", "properties": { field: { "type": "string" } } }),
    )
}

impl WithTools for Booking {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let schema = json!({ "type": "object" });
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("book", schema.clone())
                .with_task_support(TaskSupport::Required)
                .with_deferred_task(),
            neutral::Tool::new("maybe", schema)
                .with_task_support(TaskSupport::Optional)
                .with_deferred_task(),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        // Before the task: an MRTR round.
        let asked = ctx
            .client
            .elicit("user_name", form("Name?", "name"))
            .await?;
        let name = asked.content["name"]
            .as_str()
            .unwrap_or("nobody")
            .to_owned();
        let started = ctx.task.start().await;
        assert_eq!(started, ctx.task.is_task());
        if params.name == "maybe" {
            return Ok(neutral::CallToolResult::text(format!(
                "Hello, {name}! task={started}"
            )));
        }
        // After it: through the task, answered by `tasks/update`.
        let confirm = ctx.client.elicit("confirm", form("Sure?", "ok")).await?;
        Ok(neutral::CallToolResult::text(format!(
            "Hello, {name}! task={started} confirmed={}",
            confirm.accepted()
        )))
    }
}

fn dispatcher(extension: TasksExtension) -> VersionDispatcher<Booking> {
    VersionDispatcher::with_config(
        Booking,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new()
            .with_extension(Arc::new(extension.with_poll_interval_ms(Some(10)))),
    )
}

fn meta(declares: bool) -> Value {
    let mut caps = json!({ "elicitation": {} });
    if declares {
        caps["extensions"] = json!({ EXTENSION_ID: {} });
    }
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": caps,
    })
}

async fn send(svc: &mut VersionDispatcher<Booking>, id: i64, method: &str, params: Value) -> Value {
    let request = JsonRpcRequest::new(id, method, Some(params));
    let JsonRpcMessage::Response(r) = svc
        .ready()
        .await
        .unwrap()
        .call(request.into())
        .await
        .unwrap()
        .expect("a response")
    else {
        panic!("expected a response")
    };
    json!({ "result": r.result, "error": r.error.map(|e| json!({ "code": e.code })) })
}

/// Round 1 of `name`, then round 2 answering it as Alice.
async fn two_rounds(svc: &mut VersionDispatcher<Booking>, name: &str, declares: bool) -> Value {
    let first = send(
        svc,
        1,
        "tools/call",
        json!({ "name": name, "arguments": {}, "_meta": meta(declares) }),
    )
    .await;
    let first = &first["result"];
    assert_eq!(first["resultType"], "input_required", "{first}");
    assert!(first["inputRequests"]["user_name"].is_object(), "{first}");
    assert!(
        first.get("taskId").is_none(),
        "no task before the handler starts one: {first}"
    );

    let mut retry = json!({
        "name": name,
        "arguments": {},
        "inputResponses": {
            "user_name": { "action": "accept", "content": { "name": "Alice" } }
        },
        "_meta": meta(declares),
    });
    if let Some(state) = first.get("requestState") {
        retry["requestState"] = state.clone();
    }
    send(svc, 2, "tools/call", retry).await
}

async fn poll_until(svc: &mut VersionDispatcher<Booking>, task_id: &str, status: &str) -> Value {
    for i in 0..400 {
        let got = send(
            svc,
            100 + i,
            "tasks/get",
            json!({ "taskId": task_id, "_meta": meta(true) }),
        )
        .await;
        if got["result"]["status"] == status {
            return got["result"].clone();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("task {task_id} never reached {status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_rounds_run_before_the_task_and_through_it_after() {
    let mut svc = dispatcher(TasksExtension::new());
    let created = two_rounds(&mut svc, "book", true).await;
    let created = &created["result"];
    assert_eq!(created["resultType"], "task", "{created}");
    assert!(created.get("requestState").is_none(), "{created}");
    assert!(created.get("inputRequests").is_none(), "{created}");
    let task_id = created["taskId"].as_str().unwrap().to_owned();

    // The handler's next question goes through the task.
    let waiting = poll_until(&mut svc, &task_id, "input_required").await;
    assert_eq!(
        waiting["inputRequests"]["confirm"]["method"],
        "elicitation/create"
    );
    let ack = send(
        &mut svc,
        3,
        "tasks/update",
        json!({
            "taskId": task_id,
            "inputResponses": { "confirm": { "action": "accept", "content": { "ok": "yes" } } },
            "_meta": meta(true),
        }),
    )
    .await;
    assert_eq!(ack["result"]["resultType"], "complete", "{ack}");

    let done = poll_until(&mut svc, &task_id, "completed").await;
    assert_eq!(
        done["result"]["content"][0]["text"],
        "Hello, Alice! task=true confirmed=true"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_tool_still_refuses_a_client_without_the_extension() {
    let mut svc = dispatcher(TasksExtension::new());
    let out = send(
        &mut svc,
        1,
        "tools/call",
        json!({ "name": "book", "arguments": {}, "_meta": meta(false) }),
    )
    .await;
    assert_eq!(out["error"]["code"], -32021, "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_extension_start_says_no_and_the_call_finishes_inline() {
    let mut svc = dispatcher(TasksExtension::new());
    let out = two_rounds(&mut svc, "maybe", false).await;
    assert_eq!(out["result"]["resultType"], "complete", "{out}");
    assert_eq!(
        out["result"]["content"][0]["text"],
        "Hello, Alice! task=false"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_start_carries_on_inline() {
    // The policy names another tool, so the extension declines `maybe` when
    // its handler offers it: the same call finishes synchronously.
    let mut svc = dispatcher(TasksExtension::new().with_task_tools(["book"]));
    let out = two_rounds(&mut svc, "maybe", true).await;
    assert_eq!(out["result"]["resultType"], "complete", "{out}");
    assert_eq!(
        out["result"]["content"][0]["text"],
        "Hello, Alice! task=false"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_optional_tool_becomes_a_task_at_start_not_before() {
    let mut svc = dispatcher(TasksExtension::new());
    let created = two_rounds(&mut svc, "maybe", true).await;
    assert_eq!(created["result"]["resultType"], "task", "{created}");
    let task_id = created["result"]["taskId"].as_str().unwrap().to_owned();
    let done = poll_until(&mut svc, &task_id, "completed").await;
    assert_eq!(
        done["result"]["content"][0]["text"],
        "Hello, Alice! task=true"
    );
}
