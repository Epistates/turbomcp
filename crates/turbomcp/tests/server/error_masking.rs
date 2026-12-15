//! `mask_internal_errors` on a `#[server]`: the path most internal errors take
//! (`?` on a driver error inside a `#[tool]`) reaches the log, not the model.

use serde_json::{Value, json};
use turbomcp::prelude::*;
use turbomcp::tower::{Service, ServiceExt};
use turbomcp::{JsonRpcMessage, JsonRpcRequest};

#[derive(Clone)]
struct Store;

#[server(name = "store", version = "1.0.0")]
impl Store {
    /// Look something up.
    #[tool]
    async fn lookup(&self, key: String) -> McpResult<String> {
        let _ = key;
        let parsed: Value = serde_json::from_str("{ upstream said: dsn=secret-dsn")?;
        Ok(parsed.to_string())
    }
}

async fn lookup(masked: bool) -> Value {
    let builder = Store.into_server();
    let builder = if masked {
        builder.with_masked_internal_errors()
    } else {
        builder.with_verbose_internal_errors()
    };
    let mut svc = builder.build();
    let request = JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({
            "name": "lookup", "arguments": { "key": "k" },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        })),
    );
    let reply = svc
        .ready()
        .await
        .unwrap()
        .call(request.into())
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(response)) = reply else {
        panic!("expected a response");
    };
    response
        .result
        .expect("an isError result, not a JSON-RPC error")
}

#[tokio::test]
async fn a_tools_serde_failure_is_masked() {
    let result = lookup(true).await;
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("internal error (ref: "), "{text}");
}

#[tokio::test]
async fn and_visible_when_not() {
    let result = lookup(false).await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("internal error: ")
    );
}

/// Tools whose errors carry data of their own.
#[derive(Clone)]
struct Annotated;

#[server(name = "annotated", version = "1.0.0")]
impl Annotated {
    /// A missing record, with a hint.
    #[tool]
    async fn gone(&self) -> McpResult<String> {
        Err(McpError::resource_not_found("mem://gone")
            .with_data(json!({ "hint": "try mem://here" })))
    }

    /// An internal failure, with a correlation id.
    #[tool]
    async fn broken(&self) -> McpResult<String> {
        Err(McpError::internal("dsn=secret-dsn").with_data(json!({ "ref": "abc123" })))
    }

    /// A scope refusal, with the realm.
    #[tool]
    async fn guarded(&self) -> McpResult<String> {
        Err(McpError::insufficient_scope(["admin"]).with_data(json!({ "realm": "ops" })))
    }
}

async fn call_annotated(tool: &str) -> turbomcp::JsonRpcResponse {
    let mut svc = Annotated
        .into_server()
        .with_masked_internal_errors()
        .build();
    let request = JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({
            "name": tool, "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        })),
    );
    match svc
        .ready()
        .await
        .unwrap()
        .call(request.into())
        .await
        .unwrap()
    {
        Some(JsonRpcMessage::Response(response)) => response,
        other => panic!("expected a response, got {other:?}"),
    }
}

/// Data attached to a tool's error doesn't change its channel: the tool ran
/// and failed, so the model reads it in an `isError` result (the spec's
/// SHOULD), and the kind and data ride in that result's `_meta` for the
/// client, the data with the spec's own members (`uri`) beside the
/// handler's. An internal error is still masked, data and all, and a scope
/// refusal stays a refusal.
#[tokio::test]
async fn a_tools_error_with_data_is_a_tool_error_carrying_it() {
    let gone = call_annotated("gone")
        .await
        .result
        .expect("a tool error, not a protocol error");
    assert_eq!(gone["isError"], true, "{gone}");
    assert_eq!(
        gone["content"][0]["text"], "resource not found: mem://gone",
        "{gone}"
    );
    assert_eq!(gone["_meta"]["io.turbomcp/errorKind"], "resource_not_found");
    assert_eq!(
        gone["_meta"]["io.turbomcp/errorData"],
        json!({ "uri": "mem://gone", "hint": "try mem://here" })
    );

    let broken = call_annotated("broken")
        .await
        .result
        .expect("a tool error, not a protocol error");
    assert_eq!(broken["isError"], true, "{broken}");
    let text = broken["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("internal error (ref: "), "{broken}");
    assert!(!broken.to_string().contains("secret-dsn"), "{broken}");
    assert_eq!(broken["_meta"]["io.turbomcp/errorKind"], "internal");
    // Masked, the data goes with the message: it is the operator's too.
    assert!(
        broken["_meta"].get("io.turbomcp/errorData").is_none(),
        "{broken}"
    );

    let guarded = call_annotated("guarded").await;
    let result = guarded.result.expect("a refusal is a tool error");
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(
        result["_meta"]["io.turbomcp/errorKind"],
        "insufficient_scope"
    );
    assert_eq!(
        result["_meta"]["io.turbomcp/errorData"],
        json!({ "requiredScopes": ["admin"] })
    );
}

/// The same data with masking off: an internal error's detail and data both
/// reach the client, because the operator said they may.
#[tokio::test]
async fn verbose_internal_errors_keep_their_data() {
    let mut svc = Annotated
        .into_server()
        .with_verbose_internal_errors()
        .build();
    let request = JsonRpcRequest::new(
        1,
        "tools/call",
        Some(json!({
            "name": "broken", "arguments": {},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        })),
    );
    let Some(JsonRpcMessage::Response(response)) = svc
        .ready()
        .await
        .unwrap()
        .call(request.into())
        .await
        .unwrap()
    else {
        panic!("expected a response");
    };
    let result = response.result.expect("a tool error");
    assert_eq!(
        result["content"][0]["text"],
        "internal error: dsn=secret-dsn"
    );
    assert_eq!(
        result["_meta"]["io.turbomcp/errorData"],
        json!({ "ref": "abc123" })
    );
}
