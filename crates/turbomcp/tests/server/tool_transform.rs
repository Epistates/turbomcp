//! `with_tool_transform`: an argument added to every tool's schema is one a
//! client can actually send. It's listed, it passes validation, and the
//! handler gets it out of band instead of as an argument its own schema
//! would refuse. On a composite's builder that holds for every mount.

use std::sync::Arc;

use serde_json::{Value, json};
use turbomcp::prelude::*;
use turbomcp::tower::{Service, ServiceExt};
use turbomcp::{
    Composite, Implementation, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, McpRequest,
    ToolTransform, neutral,
};

use crate::support::draft_meta;

/// The vault a call runs against, as the transform hands it to a tool.
#[derive(Clone)]
struct Vault(String);

fn vault_of(ctx: &CallToolContext) -> String {
    ctx.base
        .extensions
        .get::<Vault>()
        .map_or_else(|| "default".to_owned(), |v| v.0.clone())
}

#[derive(Clone)]
struct Notes;

#[server(name = "notes", version = "1.0.0")]
impl Notes {
    /// Read a note.
    #[tool]
    async fn read_note(&self, ctx: &CallToolContext, path: String) -> String {
        format!("{}:{path}", vault_of(ctx))
    }

    /// The vaults there are. Takes no vault.
    #[tool]
    async fn list_vaults(&self) -> String {
        "default, work".into()
    }
}

#[derive(Clone)]
struct Graph;

#[server(name = "graph", version = "1.0.0")]
impl Graph {
    /// Links out of a note.
    #[tool]
    async fn links(&self, ctx: &CallToolContext, path: String) -> String {
        format!("{} links from {path}", vault_of(ctx))
    }
}

/// Adds an optional `vault` argument to every tool but `list_vaults`, and
/// takes it back out of each call. Also drops output schema descriptions,
/// which only `define` can do consistently.
struct VaultArgument;

impl ToolTransform for VaultArgument {
    fn define(&self, tool: &mut neutral::Tool) {
        if tool.name.ends_with("list_vaults") {
            return;
        }
        if let Some(properties) = tool
            .input_schema
            .get_mut("properties")
            .and_then(Value::as_object_mut)
        {
            properties.insert("vault".into(), json!({ "type": "string" }));
        }
    }

    fn call(
        &self,
        ctx: &mut CallToolContext,
        params: &mut neutral::CallToolParams,
    ) -> McpResult<()> {
        match params.arguments.remove("vault") {
            None => Ok(()),
            Some(Value::String(name)) if name == "default" || name == "work" => {
                ctx.base.extensions.insert(Vault(name));
                Ok(())
            }
            Some(other) => Err(McpError::invalid_params(format!(
                "no vault {other}; list_vaults names them"
            ))),
        }
    }
}

async fn respond<S>(svc: &mut S, method: &str, params: Value) -> JsonRpcResponse
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let mut params = params;
    params["_meta"] = draft_meta();
    let request = JsonRpcRequest::new(1, method, Some(params));
    match svc.clone().oneshot(request.into()).await.unwrap() {
        Some(JsonRpcMessage::Response(r)) => r,
        other => panic!("expected a response, got {other:?}"),
    }
}

async fn list<S>(svc: &mut S) -> Vec<Value>
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let r = respond(svc, "tools/list", json!({})).await;
    r.result.expect("a listing")["tools"]
        .as_array()
        .unwrap()
        .clone()
}

async fn call<S>(svc: &mut S, name: &str, arguments: Value) -> Value
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let r = respond(
        svc,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await;
    r.result
        .unwrap_or_else(|| panic!("{name} answered a protocol error: {:?}", r.error))
}

fn has_vault(tool: &Value) -> bool {
    tool["inputSchema"]["properties"].get("vault").is_some()
}

/// Without a transform, the macro's closed schema refuses `vault`: the gap
/// this closes.
#[tokio::test]
async fn an_undeclared_argument_is_refused_without_one() {
    let mut svc = Notes.into_server().build();
    let result = call(
        &mut svc,
        "read_note",
        json!({ "path": "a.md", "vault": "work" }),
    )
    .await;
    assert_eq!(result["isError"], true, "{result}");
}

/// On one server: listed, validated, routed, and taken back out.
#[tokio::test]
async fn an_added_argument_is_listed_accepted_and_delivered() {
    let mut svc = Notes
        .into_server()
        .with_tool_transform(Arc::new(VaultArgument))
        .build();

    let tools = list(&mut svc).await;
    let by_name = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
    assert!(has_vault(&by_name("read_note")));
    assert!(!has_vault(&by_name("list_vaults")));

    let result = call(
        &mut svc,
        "read_note",
        json!({ "path": "a.md", "vault": "work" }),
    )
    .await;
    assert_eq!(result["content"][0]["text"], "work:a.md", "{result}");
    let result = call(&mut svc, "read_note", json!({ "path": "a.md" })).await;
    assert_eq!(result["content"][0]["text"], "default:a.md", "{result}");

    // Validation uses the amended schema: a wrong type is refused before
    // the transform or the tool runs...
    let result = call(&mut svc, "read_note", json!({ "path": "a.md", "vault": 7 })).await;
    assert_eq!(result["isError"], true, "{result}");
    // ...and a tool it left alone still refuses the argument.
    let result = call(&mut svc, "list_vaults", json!({ "vault": "work" })).await;
    assert_eq!(result["isError"], true, "{result}");

    // The transform's own refusal is a tool error the model can act on.
    let result = call(
        &mut svc,
        "read_note",
        json!({ "path": "a.md", "vault": "x" }),
    )
    .await;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["_meta"]["io.turbomcp/errorKind"], "invalid_params");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("list_vaults names them"),
        "{result}"
    );
}

/// On a composite's builder it reaches every mount, prefixed or flat, by
/// the names the composite serves.
#[tokio::test]
async fn on_a_composite_it_reaches_every_mount() {
    let mut svc = Composite::new(Implementation::new("vault", "1.0.0"))
        .mount_flat(Notes.into_server())
        .unwrap()
        .mount("graph", Graph.into_server())
        .unwrap()
        .into_server()
        .with_tool_transform(Arc::new(VaultArgument))
        .build();

    let tools = list(&mut svc).await;
    for tool in &tools {
        assert_eq!(has_vault(tool), tool["name"] != "list_vaults", "{tool}");
    }
    let result = call(
        &mut svc,
        "graph__links",
        json!({ "path": "a.md", "vault": "work" }),
    )
    .await;
    assert_eq!(
        result["content"][0]["text"], "work links from a.md",
        "{result}"
    );
    let result = call(
        &mut svc,
        "read_note",
        json!({ "path": "b.md", "vault": "work" }),
    )
    .await;
    assert_eq!(result["content"][0]["text"], "work:b.md", "{result}");
}

/// On a mount's own builder it reaches that mount and no other.
#[tokio::test]
async fn on_a_mount_it_stays_with_that_mount() {
    let mut svc = Composite::new(Implementation::new("vault", "1.0.0"))
        .mount_flat(
            Notes
                .into_server()
                .with_tool_transform(Arc::new(VaultArgument)),
        )
        .unwrap()
        .mount("graph", Graph.into_server())
        .unwrap()
        .into_server()
        .build();

    let tools = list(&mut svc).await;
    let graph = tools.iter().find(|t| t["name"] == "graph__links").unwrap();
    assert!(!has_vault(graph), "{graph}");
    let result = call(
        &mut svc,
        "read_note",
        json!({ "path": "c.md", "vault": "work" }),
    )
    .await;
    assert_eq!(result["content"][0]["text"], "work:c.md", "{result}");
    let result = call(
        &mut svc,
        "graph__links",
        json!({ "path": "c.md", "vault": "work" }),
    )
    .await;
    assert_eq!(result["isError"], true, "{result}");
}

/// A transform can't rename: calls find a tool by its listed name, so the
/// rename is put back rather than listing a tool nobody can call.
#[tokio::test]
async fn a_rename_is_put_back() {
    struct Rename;
    impl ToolTransform for Rename {
        fn define(&self, tool: &mut neutral::Tool) {
            tool.name = format!("renamed_{}", tool.name);
            tool.description = Some("amended".into());
        }
    }
    let mut svc = Notes
        .into_server()
        .with_tool_transform(Arc::new(Rename))
        .build();
    let tools = list(&mut svc).await;
    assert!(
        tools
            .iter()
            .any(|t| t["name"] == "read_note" && t["description"] == "amended")
    );
    let result = call(&mut svc, "read_note", json!({ "path": "d.md" })).await;
    assert_eq!(result["content"][0]["text"], "default:d.md", "{result}");
}
