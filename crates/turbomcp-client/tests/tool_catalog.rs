//! The tool catalog the client keeps from `tools/list`, and when it learns
//! it again: once for everyone after the server says its tools changed, not
//! again after a failure until the next change, never on behalf of a caller
//! paging by hand, and once when a result breaks a schema that may be stale.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split};
use turbomcp_client::{Client, ClientBuilder, ConnectMode};
use turbomcp_core::codec::DefaultCodec;
use turbomcp_service::io::LineTransport;
use turbomcp_wire_check::CheckedTransport;

/// A scripted `2025-11-25` server. `respond(method, frame, lists)` returns the
/// frames to write, where `lists` counts the `tools/list` requests so far
/// (this one included). Each `tools/list` is answered after a short pause,
/// so callers arriving together overlap.
async fn connect<F>(lists: Arc<AtomicUsize>, mut respond: F) -> Client
where
    F: FnMut(&str, &Value, usize) -> Vec<Value> + Send + 'static,
{
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).expect("valid json");
            let Some(method) = frame.get("method").and_then(Value::as_str) else {
                continue;
            };
            let out = match method {
                "initialize" => vec![result(
                    &frame,
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": { "tools": { "listChanged": true } },
                        "serverInfo": { "name": "catalog", "version": "1.0" }
                    }),
                )],
                "notifications/initialized" | "notifications/cancelled" => continue,
                "tools/list" => {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let n = lists.fetch_add(1, SeqCst) + 1;
                    respond(method, &frame, n)
                }
                other => respond(other, &frame, lists.load(SeqCst)),
            };
            for frame in out {
                wr.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
            }
        }
    });
    let (rd, wr) = split(client_io);
    ClientBuilder::new("catalog", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_response_cache(false)
        .connect(CheckedTransport::new(LineTransport::new(
            BufReader::new(rd),
            wr,
            DefaultCodec,
        )))
        .await
        .expect("handshake")
}

fn result(frame: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": frame["id"], "result": result })
}

fn list_changed() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })
}

fn tool(name: &str) -> Value {
    json!({ "name": name, "inputSchema": { "type": "object" } })
}

fn text_result(frame: &Value) -> Value {
    result(
        frame,
        json!({ "content": [{ "type": "text", "text": "ok" }] }),
    )
}

/// Let the notification sent after the first listing land.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Twenty calls after a `list_changed` share one listing. Each used to run
/// its own full listing ahead of its call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_after_a_change_share_one_listing() {
    let lists = Arc::new(AtomicUsize::new(0));
    let client = connect(Arc::clone(&lists), |method, frame, n| match method {
        "tools/list" if n == 1 => vec![
            result(frame, json!({ "tools": [tool("search")] })),
            list_changed(),
        ],
        "tools/list" => vec![result(frame, json!({ "tools": [tool("search")] }))],
        "tools/call" => vec![text_result(frame)],
        other => panic!("unexpected method {other}"),
    })
    .await;
    client.list_all_tools().await.unwrap();
    settle().await;

    let calls = (0..20).map(|_| client.call_tool("search").arguments(Map::new()));
    for outcome in futures::future::join_all(calls).await {
        outcome.expect("each call succeeds");
    }
    assert_eq!(lists.load(SeqCst), 2, "one listing for all twenty");
}

/// A listing that fails after a change isn't tried again on every call
/// until the server says its tools changed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_relisting_is_not_retried_on_every_call() {
    let lists = Arc::new(AtomicUsize::new(0));
    let client = connect(Arc::clone(&lists), |method, frame, n| match method {
        "tools/list" if n == 1 => vec![
            result(frame, json!({ "tools": [tool("search")] })),
            list_changed(),
        ],
        "tools/list" => vec![json!({ "jsonrpc": "2.0", "id": frame["id"],
            "error": { "code": -32603, "message": "catalog unavailable" } })],
        "tools/call" => vec![text_result(frame)],
        other => panic!("unexpected method {other}"),
    })
    .await;
    client.list_all_tools().await.unwrap();
    settle().await;

    for _ in 0..3 {
        client
            .call_tool("search")
            .arguments(Map::new())
            .await
            .expect("the call goes ahead without the catalog");
    }
    assert_eq!(
        lists.load(SeqCst),
        2,
        "one failed listing, not one per call"
    );
}

/// A caller that pages the catalog itself is never made to fetch all of it
/// behind its back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_paging_by_hand_gets_no_hidden_listing() {
    let lists = Arc::new(AtomicUsize::new(0));
    let client = connect(Arc::clone(&lists), |method, frame, n| match method {
        "tools/list" if n == 1 => vec![
            result(
                frame,
                json!({ "tools": [tool("search")], "nextCursor": "p2" }),
            ),
            list_changed(),
        ],
        "tools/list" => vec![result(frame, json!({ "tools": [tool("other")] }))],
        "tools/call" => vec![text_result(frame)],
        other => panic!("unexpected method {other}"),
    })
    .await;
    client.list_tools().await.unwrap();
    settle().await;

    client
        .call_tool("search")
        .arguments(Map::new())
        .await
        .unwrap();
    assert_eq!(
        lists.load(SeqCst),
        1,
        "no listing the caller didn't ask for"
    );
}

/// Holding results to their tool's `outputSchema` (`schema-validation`).
#[cfg(feature = "schema-validation")]
mod output_schema {
    use super::*;
    use turbomcp_client::ClientError;

    fn search_with_output(schema: Value) -> Value {
        json!({ "name": "search", "inputSchema": { "type": "object" }, "outputSchema": schema })
    }

    fn requires(field: &str, kind: &str) -> Value {
        json!({
            "type": "object",
            "properties": { field: { "type": kind } },
            "required": [field]
        })
    }

    fn structured(frame: &Value) -> Value {
        result(
            frame,
            json!({
                "content": [{ "type": "text", "text": "{\"s\":\"x\"}" }],
                "structuredContent": { "s": "x" }
            }),
        )
    }

    /// A server redeployed with a new `outputSchema`, and no notification to
    /// say so: the result that breaks the old schema is checked against the
    /// new one, after one listing, and accepted. Every call used to fail until
    /// someone listed the tools again by hand.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_result_breaking_a_stale_output_schema_is_checked_against_the_fresh_one() {
        let lists = Arc::new(AtomicUsize::new(0));
        let client = connect(Arc::clone(&lists), |method, frame, n| match method {
            "tools/list" if n == 1 => vec![result(
                frame,
                json!({ "tools": [search_with_output(requires("n", "integer"))] }),
            )],
            "tools/list" => vec![result(
                frame,
                json!({ "tools": [search_with_output(requires("s", "string"))] }),
            )],
            "tools/call" => vec![structured(frame)],
            other => panic!("unexpected method {other}"),
        })
        .await;
        client.list_all_tools().await.unwrap();

        for _ in 0..3 {
            let result = client
                .call_tool("search")
                .arguments(Map::new())
                .await
                .expect("the result fits the server's current schema");
            assert_eq!(result.structured_content, Some(json!({ "s": "x" })));
        }
        assert_eq!(lists.load(SeqCst), 2, "one listing found the new schema");
    }

    /// A result that breaks a schema the server still lists is refused, and
    /// the schema is checked again only once: a server that keeps breaking its
    /// own schema doesn't cost a listing per call.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_result_breaking_a_current_output_schema_is_refused() {
        let lists = Arc::new(AtomicUsize::new(0));
        let client = connect(Arc::clone(&lists), |method, frame, _| match method {
            "tools/list" => vec![result(
                frame,
                json!({ "tools": [search_with_output(requires("n", "integer"))] }),
            )],
            "tools/call" => vec![structured(frame)],
            other => panic!("unexpected method {other}"),
        })
        .await;
        client.list_all_tools().await.unwrap();

        for _ in 0..3 {
            let err = client
                .call_tool("search")
                .arguments(Map::new())
                .await
                .expect_err("the result breaks the schema");
            assert!(matches!(err, ClientError::OutputSchema { .. }), "{err:?}");
        }
        assert_eq!(lists.load(SeqCst), 2, "the schema was checked again once");
    }
}
