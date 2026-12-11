//! `call_tool` takes whatever serializes to an arguments object, and
//! `call_tool_as` reads a tool's structured result as a type.

use serde::{Deserialize, Serialize};
use serde_json::json;
use turbomcp::client::{ClientBuilder, ClientError};
use turbomcp::prelude::*;

#[derive(Clone)]
struct Tools;

#[derive(Serialize, Deserialize, schemars::JsonSchema, Debug, PartialEq)]
struct Sum {
    total: i64,
}

#[server(name = "tools", version = "1.0.0")]
impl Tools {
    /// Add two numbers.
    #[tool]
    async fn add(&self, a: i64, b: i64) -> Json<Sum> {
        Json(Sum { total: a + b })
    }

    /// No arguments.
    #[tool]
    async fn ping(&self) -> String {
        "pong".into()
    }

    /// Always fails at the tool level.
    #[tool]
    async fn broken(&self) -> McpResult<Json<Sum>> {
        Err(McpError::tool_execution_failed("broken", "out of order"))
    }
}

#[derive(Serialize)]
struct AddArgs<'a> {
    a: i64,
    b: &'a i64,
}

async fn client() -> turbomcp::client::Client {
    turbomcp::testing::connect(Tools.into_server(), ClientBuilder::new("t", "1.0.0"))
        .await
        .expect("handshake")
}

#[tokio::test]
async fn arguments_are_anything_that_serializes_to_an_object() {
    let client = client().await;
    let from_json = client
        .call_tool("add")
        .arguments(json!({ "a": 2, "b": 3 }))
        .await
        .unwrap();
    assert_eq!(
        from_json.structured::<Sum>().unwrap(),
        Some(Sum { total: 5 })
    );

    let three = 3;
    let from_struct = client
        .call_tool("add")
        .arguments(&AddArgs { a: 4, b: &three })
        .await
        .unwrap();
    assert_eq!(
        from_struct.structured::<Sum>().unwrap(),
        Some(Sum { total: 7 })
    );

    let none = client.call_tool("ping").arguments(()).await.unwrap();
    assert_eq!(none.text_content().as_deref(), Some("pong"));
}

#[tokio::test]
async fn arguments_that_are_not_an_object_are_refused_before_sending() {
    let client = client().await;
    for bad in [json!([1, 2]), json!("a"), json!(3)] {
        let err = client
            .call_tool("add")
            .arguments(bad.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ClientError::InvalidArguments(why) if why.contains("JSON object")),
            "{bad}: {err:?}"
        );
        assert!(matches!(
            err.to_mcp_error(client.protocol_version()),
            e if matches!(e.kind(), turbomcp::McpErrorKind::InvalidParams)
        ));
    }
}

#[tokio::test]
async fn call_tool_as_reads_the_structured_result() {
    let client = client().await;
    let sum: Sum = client
        .call_tool_as("add")
        .arguments(json!({ "a": 20, "b": 22 }))
        .await
        .unwrap();
    assert_eq!(sum, Sum { total: 42 });
}

#[tokio::test]
async fn call_tool_as_makes_a_tool_failure_an_error() {
    let client = client().await;
    let err = client
        .call_tool_as::<Sum>("broken")
        .arguments(())
        .await
        .unwrap_err();
    let ClientError::ToolError { tool, result } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(tool, "broken");
    assert!(result.is_error);
    assert!(err.to_string().contains("out of order"), "{err}");
}

#[tokio::test]
async fn call_tool_as_refuses_a_result_without_structured_content() {
    let client = client().await;
    let err = client
        .call_tool_as::<Sum>("ping")
        .arguments(())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ClientError::Decode(why) if why.contains("no structuredContent")),
        "{err:?}"
    );
}
