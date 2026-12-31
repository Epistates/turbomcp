//! `notifications/tasks` over `subscriptions/listen` (`taskIds`).
//!
//! Drives the dispatcher directly, attaching a `Peer` over a test channel the
//! way a transport would; no serve driver needed to prove the push mechanism
//! and the `-32021` capability gate.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::{Service, ServiceExt};
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, McpRequest, McpResult,
};
use turbomcp_ext_tasks::{EXTENSION_ID, TasksExtension};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, ListToolsContext, McpServerCore, MethodRouter, VersionDispatcher, WithTools,
};
use turbomcp_service::Peer;

#[derive(Clone)]
struct Slow;

impl McpServerCore for Slow {
    fn server_info(&self) -> Implementation {
        Implementation::new("slow", "1.0.0")
    }
}

impl WithTools for Slow {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "slow",
            json!({"type": "object"}),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(neutral::CallToolResult::text("done"))
    }
}

fn dispatcher() -> VersionDispatcher<Slow> {
    VersionDispatcher::with_config(
        Slow,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new()
            .with_extension(Arc::new(TasksExtension::new().with_task_tools(["slow"]))),
    )
}

/// Draft `_meta`: the protocol version, optionally declaring the tasks
/// extension capability.
fn meta(_conn: &str, declare: bool) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(
        "io.modelcontextprotocol/protocolVersion".into(),
        json!("2026-07-28"),
    );
    // Required on this wire either way (SEP-2575); `declare` controls what
    // goes in it, not whether it is present.
    m.insert(
        "io.modelcontextprotocol/clientCapabilities".into(),
        if declare {
            json!({ "extensions": { EXTENSION_ID: {} } })
        } else {
            json!({})
        },
    );
    Value::Object(m)
}

/// The request as a transport would hand it over: attached to `peer`'s
/// connection.
fn on(peer: &Peer, req: JsonRpcRequest) -> McpRequest {
    McpRequest::new(req)
        .with(peer.id().clone())
        .with(peer.clone())
}

async fn call_some(
    svc: &mut VersionDispatcher<Slow>,
    peer: &Peer,
    req: JsonRpcRequest,
) -> JsonRpcMessage {
    svc.ready()
        .await
        .unwrap()
        .call(on(peer, req))
        .await
        .unwrap()
        .expect("a response")
}

async fn call_none(
    svc: &mut VersionDispatcher<Slow>,
    peer: &Peer,
    req: JsonRpcRequest,
) -> Option<JsonRpcMessage> {
    svc.ready()
        .await
        .unwrap()
        .call(on(peer, req))
        .await
        .unwrap()
}

fn as_notification(msg: JsonRpcMessage) -> JsonRpcNotification {
    match msg {
        JsonRpcMessage::Notification(n) => n,
        other => panic!("expected a notification, got {other:?}"),
    }
}

#[tokio::test]
async fn listen_then_cancel_pushes_notifications_tasks() {
    let conn = "notif-test-listen-conn";
    let mut svc = dispatcher();
    let (tx, mut rx) = mpsc::channel(16);
    let peer = Peer::new(conn, &tx);

    // 1. Create a (slow) task.
    let created = call_some(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "slow", "arguments": {}, "_meta": meta(conn, true) })),
        ),
    )
    .await;
    let JsonRpcMessage::Response(r) = created else {
        panic!("expected response")
    };
    let task_id = r.result.unwrap()["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();

    // 2. Subscribe to the task's status via subscriptions/listen.
    let listen = call_none(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            2,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta(conn, true),
                "notifications": { "taskIds": [task_id] },
            })),
        ),
    )
    .await;
    assert!(
        listen.is_none(),
        "subscriptions/listen has no JSON-RPC response"
    );

    // The first stream message is the acknowledgement, echoing our taskIds.
    let ack = as_notification(rx.recv().await.expect("ack"));
    assert_eq!(ack.method, "notifications/subscriptions/acknowledged");
    assert_eq!(
        ack.params.as_ref().unwrap()["notifications"]["taskIds"][0],
        task_id
    );
    // Then each subscribed task's state as it stands, so a change that beat
    // the subscription is not lost.
    let snapshot = as_notification(rx.recv().await.expect("initial snapshot"));
    assert_eq!(snapshot.method, "notifications/tasks");
    assert_eq!(snapshot.params.as_ref().unwrap()["status"], "working");

    // 3. Cancel the task → a `notifications/tasks` push for the cancelled state.
    let _ack = call_some(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            3,
            "tasks/cancel",
            Some(json!({ "taskId": task_id, "_meta": meta(conn, true) })),
        ),
    )
    .await;

    let pushed = as_notification(rx.recv().await.expect("notifications/tasks"));
    assert_eq!(pushed.method, "notifications/tasks");
    let params = pushed.params.as_ref().unwrap();
    assert_eq!(params["taskId"], task_id);
    assert_eq!(params["status"], "cancelled");
    // The notification is not a result — no `resultType`.
    assert!(params.get("resultType").is_none());
    // Every notification delivered on a listen stream MUST carry the
    // originating subscription's id verbatim (the listen request's id, 2).
    assert_eq!(
        params["_meta"]["io.modelcontextprotocol/subscriptionId"],
        json!(2)
    );
}

/// Each id costs a store lookup and, once subscribed, a status push, so a
/// repeated id is honored once: the acknowledgement echoes what was kept.
#[tokio::test]
async fn a_repeated_task_id_is_subscribed_once() {
    let conn = "notif-test-repeat-conn";
    let mut svc = dispatcher();
    let (tx, mut rx) = mpsc::channel(16);
    let peer = Peer::new(conn, &tx);
    let created = call_some(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "slow", "arguments": {}, "_meta": meta(conn, true) })),
        ),
    )
    .await;
    let JsonRpcMessage::Response(r) = created else {
        panic!("expected response")
    };
    let task_id = r.result.unwrap()["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    let listen = call_none(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            2,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta(conn, true),
                "notifications": { "taskIds": [task_id, task_id, task_id] },
            })),
        ),
    )
    .await;
    assert!(listen.is_none());
    let ack = as_notification(rx.recv().await.expect("ack"));
    assert_eq!(
        ack.params.as_ref().unwrap()["notifications"]["taskIds"],
        json!([task_id])
    );
}

#[tokio::test]
async fn non_declaring_listen_with_task_ids_is_missing_capability() {
    let conn = "notif-test-undeclared-conn";
    let mut svc = dispatcher();
    let (tx, _rx) = mpsc::channel(16);
    let peer = Peer::new(conn, &tx);

    // subscriptions/listen with taskIds but WITHOUT declaring the extension.
    let out = call_some(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            1,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta(conn, false),
                "notifications": { "taskIds": ["whatever"] },
            })),
        ),
    )
    .await;
    let JsonRpcMessage::Response(r) = out else {
        panic!("expected an error response")
    };
    let err = r.error.expect("missing-capability error");
    assert_eq!(
        err.code,
        turbomcp_core::codes::MISSING_REQUIRED_CLIENT_CAPABILITY
    );
    assert_eq!(
        err.data.unwrap()["requiredCapabilities"]["extensions"][EXTENSION_ID],
        json!({})
    );
}

#[tokio::test]
async fn listen_without_task_ids_is_unaffected_by_the_extension() {
    // A plain resources/tools listen (no taskIds) still works; the extension
    // returns NotApplicable and contributes nothing to the ack.
    let conn = "notif-test-plain-conn";
    let mut svc = dispatcher();
    let (tx, mut rx) = mpsc::channel(16);
    let peer = Peer::new(conn, &tx);

    let out = call_none(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            1,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta(conn, true),
                "notifications": { "toolsListChanged": true },
            })),
        ),
    )
    .await;
    assert!(out.is_none());
    let ack = as_notification(rx.recv().await.expect("ack"));
    assert_eq!(
        ack.params.as_ref().unwrap()["notifications"]["toolsListChanged"],
        true
    );
    assert!(
        ack.params.as_ref().unwrap()["notifications"]
            .get("taskIds")
            .is_none()
    );
}

/// A cancelled listen stops the extension's pushes too. Only the core
/// subscription used to be removed, so task-status notifications kept arriving
/// tagged with a subscription the client had closed.
#[tokio::test]
async fn a_cancelled_listen_stops_task_notifications() {
    let conn = "notif-test-cancelled-listen";
    let mut svc = dispatcher();
    let (tx, mut rx) = mpsc::channel(16);
    let peer = Peer::new(conn, &tx);

    let created = call_some(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "slow", "arguments": {}, "_meta": meta(conn, true) })),
        ),
    )
    .await;
    let JsonRpcMessage::Response(r) = created else {
        panic!("expected response")
    };
    let task_id = r.result.unwrap()["taskId"].as_str().unwrap().to_owned();

    call_none(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            2,
            "subscriptions/listen",
            Some(json!({ "_meta": meta(conn, true), "notifications": { "taskIds": [task_id] } })),
        ),
    )
    .await;
    let ack = as_notification(rx.recv().await.expect("ack"));
    assert_eq!(ack.method, "notifications/subscriptions/acknowledged");
    let _snapshot = rx.recv().await.expect("initial snapshot");

    // The client ends the subscription by cancelling its listen request.
    let cancel = JsonRpcNotification::new(
        "notifications/cancelled",
        Some(json!({ "requestId": 2, "_meta": meta(conn, true) })),
    );
    let out = svc
        .ready()
        .await
        .unwrap()
        .call(
            McpRequest::new(cancel)
                .with(peer.id().clone())
                .with(peer.clone()),
        )
        .await
        .unwrap();
    assert!(out.is_none());

    call_some(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            3,
            "tasks/cancel",
            Some(json!({ "taskId": task_id, "_meta": meta(conn, true) })),
        ),
    )
    .await;
    let pushed = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(
        pushed.is_err(),
        "a notification arrived on a cancelled subscription: {pushed:?}"
    );
}

/// One listen looks up a bounded number of ids however large the store is:
/// each id is a lookup under the store's lock.
#[tokio::test]
async fn one_listen_looks_up_a_bounded_number_of_task_ids() {
    let conn = "notif-test-bounded-conn";
    let mut svc = VersionDispatcher::with_config(
        Slow,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(
            TasksExtension::new()
                .with_task_tools(["slow"])
                .with_capacity(100_000)
                .with_owner_limit(100_000),
        )),
    );
    let (tx, mut rx) = mpsc::channel(16);
    let peer = Peer::new(conn, &tx);
    let mut task_ids = Vec::new();
    for id in 0..300 {
        let created = call_some(
            &mut svc,
            &peer,
            JsonRpcRequest::new(
                id,
                "tools/call",
                Some(json!({ "name": "slow", "arguments": {}, "_meta": meta(conn, true) })),
            ),
        )
        .await;
        let JsonRpcMessage::Response(r) = created else {
            panic!("expected response")
        };
        task_ids.push(r.result.unwrap()["taskId"].as_str().unwrap().to_owned());
    }
    let listen = call_none(
        &mut svc,
        &peer,
        JsonRpcRequest::new(
            1_000,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta(conn, true),
                "notifications": { "taskIds": task_ids },
            })),
        ),
    )
    .await;
    assert!(listen.is_none());
    let ack = as_notification(rx.recv().await.expect("ack"));
    let acknowledged = ack.params.as_ref().unwrap()["notifications"]["taskIds"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(acknowledged, 256);
}

#[test]
fn tasks_extension_requires_client_declaration() {
    use turbomcp_server::Extension as _;
    assert!(TasksExtension::new().requires_client_declaration());
}

/// Catch-up status pushed when a second subscriber activates on an in-flight
/// task must go only to the new subscriber; existing subscribers must not
/// receive duplicate `working` notifications.
#[tokio::test]
async fn second_subscriber_catch_up_does_not_duplicate_existing_subscriber() {
    let mut svc = dispatcher();
    let (tx_a, mut rx_a) = mpsc::channel(16);
    let peer_a = Peer::new("notif-dup-a", &tx_a);
    let (tx_b, mut rx_b) = mpsc::channel(16);
    let peer_b = Peer::new("notif-dup-b", &tx_b);

    let created = call_some(
        &mut svc,
        &peer_a,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "slow", "arguments": {}, "_meta": meta("a", true) })),
        ),
    )
    .await;
    let JsonRpcMessage::Response(r) = created else {
        panic!("expected response")
    };
    let task_id = r.result.unwrap()["taskId"].as_str().unwrap().to_owned();

    // Subscriber A listens and consumes its ack + initial snapshot.
    call_none(
        &mut svc,
        &peer_a,
        JsonRpcRequest::new(
            10,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta("a", true),
                "notifications": { "taskIds": [task_id] },
            })),
        ),
    )
    .await;
    let ack_a = as_notification(rx_a.recv().await.expect("ack A"));
    assert_eq!(ack_a.method, "notifications/subscriptions/acknowledged");
    let snap_a = as_notification(rx_a.recv().await.expect("snapshot A"));
    assert_eq!(snap_a.method, "notifications/tasks");
    assert_eq!(snap_a.params.as_ref().unwrap()["status"], "working");

    // Subscriber B listens on the same task.
    call_none(
        &mut svc,
        &peer_b,
        JsonRpcRequest::new(
            20,
            "subscriptions/listen",
            Some(json!({
                "_meta": meta("b", true),
                "notifications": { "taskIds": [task_id] },
            })),
        ),
    )
    .await;
    let ack_b = as_notification(rx_b.recv().await.expect("ack B"));
    assert_eq!(ack_b.method, "notifications/subscriptions/acknowledged");
    let snap_b = as_notification(rx_b.recv().await.expect("snapshot B"));
    assert_eq!(snap_b.method, "notifications/tasks");
    assert_eq!(snap_b.params.as_ref().unwrap()["status"], "working");
    assert_eq!(
        snap_b.params.as_ref().unwrap()["_meta"]["io.modelcontextprotocol/subscriptionId"],
        json!(20)
    );

    // Subscriber A MUST NOT have received a duplicate status snapshot.
    let dup = tokio::time::timeout(Duration::from_millis(150), rx_a.recv()).await;
    assert!(
        dup.is_err(),
        "existing subscriber A received duplicate catch-up notification: {dup:?}"
    );

    // Cancelling the task still notifies both A and B with their own subscription IDs.
    let _ = call_some(
        &mut svc,
        &peer_a,
        JsonRpcRequest::new(
            30,
            "tasks/cancel",
            Some(json!({ "taskId": task_id, "_meta": meta("a", true) })),
        ),
    )
    .await;
    let cancel_a = as_notification(rx_a.recv().await.expect("cancel A"));
    assert_eq!(cancel_a.params.as_ref().unwrap()["status"], "cancelled");
    assert_eq!(
        cancel_a.params.as_ref().unwrap()["_meta"]["io.modelcontextprotocol/subscriptionId"],
        json!(10)
    );
    let cancel_b = as_notification(rx_b.recv().await.expect("cancel B"));
    assert_eq!(cancel_b.params.as_ref().unwrap()["status"], "cancelled");
    assert_eq!(
        cancel_b.params.as_ref().unwrap()["_meta"]["io.modelcontextprotocol/subscriptionId"],
        json!(20)
    );
}
