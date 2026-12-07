//! How `#[server]` reads its markers and what they put in a tool's schema:
//! qualified marker paths register, `schema_extend` merges instead of
//! replacing, and an optional `#[mcp_header]` parameter is typed as the plain
//! primitive a strict client accepts. A schema that puts some of its
//! properties in branches is closed without refusing them.

use serde_json::{Value, json};
use tower::ServiceExt;
use turbomcp::{JsonRpcMessage, JsonRpcRequest};
// A `use` alias the macro can't know about: markers are matched by their
// last segment, so they register through it too.
use turbomcp as mcp;

#[derive(Clone)]
struct Markers;

/// A move whose kind decides its other fields: schemars puts the root's
/// `label` in `properties` and each kind's fields in `oneOf` branches.
#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Step {
    label: String,
    #[serde(flatten)]
    kind: Kind,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Kind {
    Walk { steps: u32 },
    Turn { degrees: i32 },
}

#[mcp::server(name = "markers", version = "1.0.0")]
impl Markers {
    /// Spelled with its full path, as a lint policy might require.
    #[turbomcp::tool]
    async fn qualified(&self) -> String {
        "registered".into()
    }

    /// Spelled through a `use` alias, as beta.1 accepted.
    #[mcp::tool]
    async fn aliased(&self, #[mcp::description("Who to greet")] name: String) -> String {
        name
    }

    #[tool(schema_extend = r#"{"properties":{"age":{"minimum":18}},"required":["age"]}"#)]
    async fn enroll(&self, name: String, age: Option<i64>) -> String {
        format!("{name}:{age:?}")
    }

    #[tool]
    async fn step(&self, turbomcp::Params(step): turbomcp::Params<Step>) -> String {
        match step.kind {
            Kind::Walk { steps } => format!("{}: walk {steps}", step.label),
            Kind::Turn { degrees } => format!("{}: turn {degrees}", step.label),
        }
    }

    /// The extension adds a property only a branch declares.
    #[tool(schema_extend = r#"{"anyOf":[{"properties":{"note":{"type":"string"}}}]}"#)]
    async fn tagged(&self, name: String) -> String {
        name
    }

    #[tool]
    async fn locate(&self, city: String, #[mcp_header] zone: Option<String>) -> String {
        format!("{city}@{zone:?}")
    }
}

async fn rpc(method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let msg: JsonRpcMessage = JsonRpcRequest::new(1, method, Some(params)).into();
    let reply = Markers
        .into_server()
        .build()
        .oneshot(msg.into())
        .await
        .unwrap()
        .unwrap();
    serde_json::to_value(reply).unwrap()
}

async fn tools() -> Vec<Value> {
    rpc("tools/list", json!({})).await["result"]["tools"]
        .as_array()
        .unwrap()
        .clone()
}

fn tool<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools
        .iter()
        .find(|t| t["name"] == name)
        .unwrap_or_else(|| panic!("no tool {name}: {tools:#?}"))
}

#[tokio::test]
async fn a_path_qualified_marker_registers() {
    let tools = tools().await;
    tool(&tools, "qualified");
}

#[tokio::test]
async fn a_marker_through_a_use_alias_registers() {
    let tools = tools().await;
    let aliased = tool(&tools, "aliased");
    assert_eq!(
        aliased["inputSchema"]["properties"]["name"]["description"],
        "Who to greet"
    );
}

/// Adding a bound to one property keeps the others, and `required` is the
/// union. A top-level replace used to drop `name` from `properties` while
/// leaving it required under `additionalProperties: false`, so no call could
/// ever satisfy the schema.
#[tokio::test]
async fn schema_extend_merges_into_the_generated_schema() {
    let tools = tools().await;
    let schema = &tool(&tools, "enroll")["inputSchema"];
    assert_eq!(schema["properties"]["age"]["minimum"], 18);
    assert!(
        schema["properties"]["age"].get("type").is_some(),
        "kept: {schema}"
    );
    assert!(schema["properties"].get("name").is_some(), "kept: {schema}");
    let required: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        required.contains(&"name") && required.contains(&"age"),
        "{required:?}"
    );
}

/// `Option<String>` renders as `["string", "null"]`, which a strict client
/// rejects as a header target. The mark types it as plain `string`; being
/// absent from `required` already makes it optional.
#[tokio::test]
async fn an_optional_header_param_is_typed_as_its_primitive() {
    let tools = tools().await;
    let zone = &tool(&tools, "locate")["inputSchema"]["properties"]["zone"];
    assert_eq!(zone["type"], "string", "{zone}");
    assert_eq!(zone["x-mcp-header"], "zone");
}

/// `additionalProperties: false` sees only the root's own `properties`, so
/// it refused every field a flattened enum's branch declares, and no call
/// could succeed. Such a root is closed with `unevaluatedProperties: false`,
/// which counts what the branch that matched evaluated, and an argument no
/// branch declares is still refused.
#[tokio::test]
async fn a_schema_with_branches_admits_their_fields_and_nothing_else() {
    let tools = tools().await;
    let schema = &tool(&tools, "step")["inputSchema"];
    assert_eq!(schema["unevaluatedProperties"], false, "{schema}");
    assert!(schema.get("additionalProperties").is_none(), "{schema}");

    let call = |arguments: Value| {
        rpc(
            "tools/call",
            json!({ "name": "step", "arguments": arguments }),
        )
    };
    let walk = call(json!({ "label": "a", "kind": "walk", "steps": 3 })).await;
    assert_eq!(walk["result"]["content"][0]["text"], "a: walk 3", "{walk}");
    let turn = call(json!({ "label": "b", "kind": "turn", "degrees": -90 })).await;
    assert_eq!(
        turn["result"]["content"][0]["text"], "b: turn -90",
        "{turn}"
    );

    // A field of the other branch, or of none, is still an unknown argument.
    for stray in [
        json!({ "label": "a", "kind": "walk", "steps": 3, "degrees": 5 }),
        json!({ "label": "a", "kind": "walk", "steps": 3, "speed": 2 }),
    ] {
        let reply = call(stray.clone()).await;
        assert!(
            reply["result"]["isError"] == true || reply.get("error").is_some(),
            "{stray} was accepted: {reply}"
        );
    }
}

/// A `schema_extend` that adds a branch is closed the same way: the rule is
/// applied to the schema the tool advertises, not to the derived one.
#[tokio::test]
async fn an_extended_schema_with_a_branch_admits_its_fields() {
    let tools = tools().await;
    let schema = &tool(&tools, "tagged")["inputSchema"];
    assert_eq!(schema["unevaluatedProperties"], false, "{schema}");
    let reply = rpc(
        "tools/call",
        json!({ "name": "tagged", "arguments": { "name": "x", "note": "y" } }),
    )
    .await;
    assert_eq!(reply["result"]["content"][0]["text"], "x", "{reply}");
}
