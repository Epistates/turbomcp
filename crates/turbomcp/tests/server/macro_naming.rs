//! Wire names are decoupled from Rust identifiers.
//!
//! A tool's name is a public contract. Welding it to the Rust method name means
//! an internal rename silently breaks every client, and rules out names that
//! aren't valid Rust identifiers (`search.web`, `list-files`) — which real MCP
//! servers do use. `name = "…"` separates the two; the method name remains the
//! default.
//!
//! This file also pins that two `#[server]` impls can coexist in one module:
//! the generated per-tool argument structs are qualified by the server type, so
//! a shared tool name no longer collides.

use serde_json::{Map, Value, json};
use tower::{Service, ServiceExt};
use turbomcp::prelude::*;
use turbomcp::{JsonRpcMessage, JsonRpcRequest, McpServerCore};

#[derive(Clone)]
struct Renamed;

#[server(name = "renamed", version = "1.0.0")]
impl Renamed {
    /// Exposed under a name that is not a valid Rust identifier.
    #[tool(name = "search.web", description = "Search the web")]
    async fn search_web(&self, q: String) -> String {
        format!("searched {q}")
    }

    /// Default: the method name.
    #[tool]
    async fn plain(&self) -> String {
        "plain".into()
    }

    /// A raw identifier: `r#` is Rust lexis, not part of the name a client
    /// sees — and `#` is not a character the spec permits in a tool name.
    #[tool]
    async fn r#type(&self) -> String {
        "raw".into()
    }

    #[prompt(name = "summarize-text", description = "Summarize")]
    async fn summarize(&self, text: String) -> McpResult<String> {
        Ok(format!("summary: {text}"))
    }

    /// A raw-identifier prompt argument: the client names it `type`.
    #[prompt]
    async fn classify(&self, r#type: String) -> McpResult<String> {
        Ok(format!("type: {type_}", type_ = r#type))
    }
}

/// A second server in the same module, sharing a tool name with the first.
#[derive(Clone)]
struct Other;

#[server(name = "other", version = "1.0.0")]
impl Other {
    #[tool]
    async fn plain(&self) -> String {
        "other".into()
    }
}

/// Dispatch one request against an already-built dispatcher.
///
/// Takes the *built* service rather than the server value: `#[server]` emits an
/// inherent `into_server()` that pre-registers the discovered capabilities, and
/// inherent methods only shadow the blanket `IntoServerBuilder::into_server`
/// when the receiver's type is concrete. A generic helper would silently get the
/// capability-less blanket one.
async fn call<S>(mut svc: turbomcp::VersionDispatcher<S>, req: JsonRpcRequest) -> Value
where
    S: McpServerCore + Clone,
{
    let resp = svc
        .ready()
        .await
        .expect("ready")
        .call(JsonRpcMessage::Request(req).into())
        .await
        .expect("dispatch");
    match resp {
        Some(JsonRpcMessage::Response(r)) => serde_json::to_value(r).expect("serialize"),
        other => panic!("expected a response, got {other:?}"),
    }
}

fn draft(method: &str, mut params: Map<String, Value>) -> JsonRpcRequest {
    params.insert(
        "_meta".into(),
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }),
    );
    JsonRpcRequest::new(1, method, Some(Value::Object(params)))
}

#[tokio::test]
async fn tools_list_reports_the_wire_name() {
    let body = call(
        Renamed.into_server().build(),
        draft("tools/list", Map::new()),
    )
    .await;
    let names: Vec<_> = body["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, ["search.web", "plain", "type"]);
}

/// A raw-identifier method is reachable under its unprefixed name.
#[tokio::test]
async fn a_raw_identifier_method_drops_its_prefix() {
    let mut params = Map::new();
    params.insert("name".into(), json!("type"));
    params.insert("arguments".into(), json!({}));
    let body = call(Renamed.into_server().build(), draft("tools/call", params)).await;
    assert_eq!(body["result"]["content"][0]["text"], "raw", "got {body}");
}

#[tokio::test]
async fn a_renamed_tool_is_called_by_its_wire_name() {
    let mut params = Map::new();
    params.insert("name".into(), json!("search.web"));
    params.insert("arguments".into(), json!({ "q": "rust" }));
    let body = call(Renamed.into_server().build(), draft("tools/call", params)).await;
    assert_eq!(
        body["result"]["content"][0]["text"], "searched rust",
        "got {body}"
    );

    // The Rust method name is not a wire name once `name = "…"` is set.
    let mut params = Map::new();
    params.insert("name".into(), json!("search_web"));
    params.insert("arguments".into(), json!({ "q": "rust" }));
    let body = call(Renamed.into_server().build(), draft("tools/call", params)).await;
    assert_eq!(
        body["error"]["code"], -32602,
        "the Rust name must not also resolve: {body}"
    );
}

#[tokio::test]
async fn an_unrenamed_tool_still_uses_its_method_name() {
    let mut params = Map::new();
    params.insert("name".into(), json!("plain"));
    params.insert("arguments".into(), json!({}));
    let body = call(Renamed.into_server().build(), draft("tools/call", params)).await;
    assert_eq!(body["result"]["content"][0]["text"], "plain");
}

#[tokio::test]
async fn prompts_honor_the_wire_name_too() {
    let body = call(
        Renamed.into_server().build(),
        draft("prompts/list", Map::new()),
    )
    .await;
    assert_eq!(body["result"]["prompts"][0]["name"], "summarize-text");

    let mut params = Map::new();
    params.insert("name".into(), json!("summarize-text"));
    params.insert("arguments".into(), json!({ "text": "hello" }));
    let body = call(Renamed.into_server().build(), draft("prompts/get", params)).await;
    assert_eq!(
        body["result"]["messages"][0]["content"]["text"], "summary: hello",
        "got {body}"
    );
}

/// Two servers in one module, both with a `plain` tool: the generated argument
/// structs must not collide, and each must dispatch to its own handler.
#[tokio::test]
async fn two_servers_in_one_module_may_share_a_tool_name() {
    let mut params = Map::new();
    params.insert("name".into(), json!("plain"));
    params.insert("arguments".into(), json!({}));
    let a = call(
        Renamed.into_server().build(),
        draft("tools/call", params.clone()),
    )
    .await;
    let b = call(Other.into_server().build(), draft("tools/call", params)).await;
    assert_eq!(a["result"]["content"][0]["text"], "plain");
    assert_eq!(b["result"]["content"][0]["text"], "other");
}

/// A raw-identifier prompt argument is listed and looked up without its
/// `r#`, like a raw-identifier tool name.
#[tokio::test]
async fn a_raw_identifier_prompt_argument_drops_its_prefix() {
    let body = call(
        Renamed.into_server().build(),
        draft("prompts/list", Map::new()),
    )
    .await;
    let classify = body["result"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "classify")
        .expect("listed")
        .clone();
    assert_eq!(classify["arguments"][0]["name"], "type", "{classify}");

    let mut params = Map::new();
    params.insert("name".into(), json!("classify"));
    params.insert("arguments".into(), json!({ "type": "bug" }));
    let body = call(Renamed.into_server().build(), draft("prompts/get", params)).await;
    assert_eq!(
        body["result"]["messages"][0]["content"]["text"], "type: bug",
        "got {body}"
    );
}

/// Two tools may share a wire name under `#[cfg]` predicates that are never
/// true together: a build has one of them, served under that name. (`test`
/// holds in a test build, so `not(test)` doesn't.)
#[derive(Clone)]
struct PerPlatform;

#[server(name = "per-platform", version = "1.0.0")]
impl PerPlatform {
    #[cfg(test)]
    #[tool(name = "open")]
    async fn open_here(&self) -> String {
        "here".into()
    }

    #[cfg(not(test))]
    #[tool(name = "open")]
    async fn open_elsewhere(&self) -> String {
        "elsewhere".into()
    }
}

#[tokio::test]
async fn exclusive_cfg_variants_may_share_a_tool_name() {
    let body = call(
        PerPlatform.into_server().build(),
        draft("tools/list", Map::new()),
    )
    .await;
    let names: Vec<&Value> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["name"])
        .collect();
    assert_eq!(names, [&json!("open")]);

    let mut params = Map::new();
    params.insert("name".into(), json!("open"));
    params.insert("arguments".into(), json!({}));
    let body = call(
        PerPlatform.into_server().build(),
        draft("tools/call", params),
    )
    .await;
    assert_eq!(body["result"]["content"][0]["text"], "here", "{body}");
}

/// A type of the application's own that happens to share a context's name.
mod app {
    #[derive(serde::Deserialize, schemars::JsonSchema)]
    pub struct RequestContext {
        pub trace: String,
    }
}

/// Handlers that beta.2 compiled and the macro has to keep compiling: a
/// lifetime parameter (only types and consts can't be chosen per request),
/// and an argument of the application's own type named like a context.
#[derive(Clone)]
struct Borrowing;

#[server(name = "borrowing", version = "1.0.0")]
impl Borrowing {
    #[tool]
    async fn label<'a>(&'a self, ctx: &'a CallToolContext) -> String {
        let _ = ctx;
        "labelled".into()
    }

    #[tool]
    async fn trace(&self, request: app::RequestContext) -> String {
        request.trace
    }
}

#[tokio::test]
async fn lifetimes_and_look_alike_argument_types_compile() {
    let body = call(
        Borrowing.into_server().build(),
        draft("tools/list", Map::new()),
    )
    .await;
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, ["label", "trace"]);
}
