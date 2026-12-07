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

/// Data attached to a tool's error makes it a protocol error, the only
/// answer that can carry `data`, with the named error's code. An internal
/// error is still masked, data and all, and a scope refusal stays a refusal.
#[tokio::test]
async fn a_tools_error_with_data_answers_as_the_error_it_is() {
    let gone = call_annotated("gone")
        .await
        .error
        .expect("a protocol error");
    assert_eq!(gone.code, turbomcp::codes::INVALID_PARAMS);
    assert_eq!(
        gone.data,
        Some(json!({ "uri": "mem://gone", "hint": "try mem://here" }))
    );

    let broken = call_annotated("broken")
        .await
        .error
        .expect("a protocol error");
    assert_eq!(broken.code, turbomcp::codes::INTERNAL_ERROR);
    assert!(
        broken.message.starts_with("internal error (ref: "),
        "{broken:?}"
    );
    assert!(!broken.message.contains("secret-dsn"), "{broken:?}");
    // Masked, the data goes with the message: it is the operator's too.
    assert_eq!(broken.data, None);

    let guarded = call_annotated("guarded").await;
    let result = guarded.result.expect("a refusal is a tool error");
    assert_eq!(result["isError"], true, "{result}");
}
