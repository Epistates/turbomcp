use crate::*;

#[test]
fn doc_comments_read_as_descriptions() {
    use crate::__macro_support::doc_description as d;
    assert_eq!(d(" Greet someone."), "Greet someone.");
    assert_eq!(
        d(" Search the index for documents\n matching the query.\n\n Results are ranked."),
        "Search the index for documents matching the query.\n\nResults are ranked."
    );
    assert_eq!(
        d(" Modes:\n\n - fast: skip ranking\n - full: rank\n   everything"),
        "Modes:\n\n- fast: skip ranking\n- full: rank everything"
    );
    assert_eq!(
        d(" Run it.\n\n # Errors\n\n When the disk is full."),
        "Run it."
    );
    assert_eq!(
        d(" Example call:\n\n ```json\n {\"a\": 1}\n ```\n After."),
        "Example call:\n\n```json\n{\"a\": 1}\n```\n\nAfter."
    );
    assert_eq!(
        d("Plain text from include_str!\n\nTwo paragraphs."),
        "Plain text from include_str!\n\nTwo paragraphs."
    );
}

use serde_json::json;
use tower::{Service, ServiceExt};
use turbomcp_core::{Implementation, JsonRpcMessage, JsonRpcRequest, McpResult};
use turbomcp_protocol::neutral;

#[derive(Clone)]
struct Calculator;

impl McpServerCore for Calculator {
    fn server_info(&self) -> Implementation {
        Implementation::new("calculator", "0.1.0")
    }
    fn instructions(&self) -> Option<String> {
        Some("A demo calculator server.".into())
    }
}

impl WithTools for Calculator {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "add",
            json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}),
        )
        .with_description("Add two numbers")]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        if params.name != "add" {
            return Ok(neutral::CallToolResult::error(format!(
                "unknown tool: {}",
                params.name
            )));
        }
        let a = params
            .arguments
            .get("a")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let b = params
            .arguments
            .get("b")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        Ok(neutral::CallToolResult::text(format!("{}", a + b)))
    }
}

fn dispatcher() -> VersionDispatcher<Calculator> {
    VersionDispatcher::new(Calculator, MethodRouter::new().with_tools())
}

/// Build draft `_meta` carrying the per-request protocol version.
fn draft_meta() -> serde_json::Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

async fn call(svc: &mut VersionDispatcher<Calculator>, req: JsonRpcRequest) -> JsonRpcMessage {
    svc.ready()
        .await
        .unwrap()
        .call(req.into())
        .await
        .unwrap()
        .expect("request should produce a response")
}

/// The `2026-07-28` request envelope's fields must have the schema's
/// types: `clientCapabilities` an object, not `null`.
#[tokio::test]
async fn a_mistyped_envelope_field_is_refused() {
    let mut svc = dispatcher();
    let resp = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/list",
            Some(json!({ "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": null,
            }})),
        ),
    )
    .await;
    let JsonRpcMessage::Response(r) = resp else {
        panic!()
    };
    let err = r.error.expect("refused");
    assert_eq!(err.code, turbomcp_core::codes::INVALID_PARAMS);
    assert_eq!(
        err.data.unwrap()["missingField"],
        "io.modelcontextprotocol/clientCapabilities"
    );
}

/// A second request under an id still in flight on the same connection
/// is refused, rather than taking over the first's cancellation.
#[tokio::test]
async fn a_duplicate_in_flight_id_is_refused() {
    let mut svc = dispatcher();
    let conn = turbomcp_core::ConnectionId::new("dup-conn");
    let req = || {
        turbomcp_core::McpRequest::new(JsonRpcRequest::new(
            7,
            "tools/list",
            Some(json!({ "_meta": draft_meta() })),
        ))
        .with(conn.clone())
    };
    // The first is registered when called, before it is polled.
    let first = svc.ready().await.unwrap().call(req());
    let second = svc.ready().await.unwrap().call(req()).await.unwrap();
    let Some(JsonRpcMessage::Response(r)) = second else {
        panic!()
    };
    assert_eq!(
        r.error.expect("refused").code,
        turbomcp_core::codes::INVALID_REQUEST
    );
    let Some(JsonRpcMessage::Response(r)) = first.await.unwrap() else {
        panic!()
    };
    assert!(r.error.is_none(), "the first still answers");
}

/// A session keeps its `clientInfo` for its whole life and copies it into
/// every request, so an oversized one is refused at `initialize`, as
/// oversized capabilities are.
#[tokio::test]
async fn an_oversized_client_info_is_refused() {
    let mut svc = crate::LegacySessionAdapter::new(dispatcher());
    let icon = format!("data:image/png;base64,{}", "A".repeat(80 * 1024));
    let resp = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(
                1,
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "c", "version": "1", "icons": [{ "src": icon }] },
                })),
            )
            .into(),
        )
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(r)) = resp else {
        panic!()
    };
    let err = r.error.expect("refused");
    assert_eq!(err.code, turbomcp_core::codes::INVALID_PARAMS);
    assert!(
        err.message.contains("clientInfo exceeds"),
        "{}",
        err.message
    );
}

/// A session speaks the revision it negotiated: a request stating
/// another is refused rather than answered in the other's shape.
#[tokio::test]
async fn a_request_stating_another_revision_than_its_session_is_refused() {
    let mut svc = crate::LegacySessionAdapter::new(dispatcher());
    let init = |id| {
        JsonRpcRequest::new(
            id,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            })),
        )
    };
    svc.ready()
        .await
        .unwrap()
        .call(init(1).into())
        .await
        .unwrap();
    let resp = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(
                2,
                "tools/list",
                Some(json!({ "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2025-11-25"
                }})),
            )
            .into(),
        )
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(r)) = resp else {
        panic!()
    };
    assert_eq!(
        r.error.expect("refused").code,
        turbomcp_core::codes::INVALID_REQUEST
    );
}

/// What a server says about itself beyond name and version
/// (`description`, `websiteUrl`) reaches the client on both handshakes.
#[tokio::test]
async fn implementation_extras_reach_the_wire() {
    #[derive(Clone)]
    struct Described;
    impl McpServerCore for Described {
        fn server_info(&self) -> Implementation {
            Implementation::new("described", "1.0.0")
                .with_description("A server with a story")
                .with_website_url("https://example.com")
        }
    }
    let mut svc = VersionDispatcher::new(Described, MethodRouter::new());
    let discover = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(1, "server/discover", Some(json!({ "_meta": draft_meta() })))
                .into(),
        )
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(r)) = discover else {
        panic!()
    };
    let info = &r.result.unwrap()["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(info["description"], "A server with a story");
    assert_eq!(info["websiteUrl"], "https://example.com");

    let mut svc =
        crate::LegacySessionAdapter::new(VersionDispatcher::new(Described, MethodRouter::new()));
    let init = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(
                2,
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "c", "version": "1" },
                })),
            )
            .into(),
        )
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(r)) = init else {
        panic!()
    };
    assert_eq!(
        r.result.unwrap()["serverInfo"]["description"],
        "A server with a story"
    );
}

#[tokio::test]
async fn discover_advertises_tools_and_versions() {
    let mut svc = dispatcher();
    let resp = call(
        &mut svc,
        JsonRpcRequest::new(1, "server/discover", Some(json!({ "_meta": draft_meta() }))),
    )
    .await;
    let JsonRpcMessage::Response(r) = resp else {
        panic!("expected response")
    };
    let result = r.result.expect("discover result");
    // Identity rides in `_meta` on the frozen `2026-07-28` (the RC had
    // briefly made it a first-class `serverInfo` field).
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "calculator"
    );
    assert_eq!(result["capabilities"]["tools"]["listChanged"], true);
    assert_eq!(result["resultType"], "complete");
    let versions = result["supportedVersions"].as_array().unwrap();
    assert!(versions.iter().any(|v| v == "2026-07-28"));
    assert!(versions.iter().any(|v| v == "2025-11-25"));
    assert_eq!(result["instructions"], "A demo calculator server.");
}

#[tokio::test]
async fn tools_list_returns_registered_tools() {
    let mut svc = dispatcher();
    let req = JsonRpcRequest::new(2, "tools/list", Some(json!({ "_meta": draft_meta() })));
    let JsonRpcMessage::Response(r) = call(&mut svc, req).await else {
        panic!()
    };
    let result = r.result.unwrap();
    assert_eq!(result["tools"][0]["name"], "add");
    assert_eq!(result["tools"][0]["description"], "Add two numbers");
    assert_eq!(result["resultType"], "complete");
    // "Servers SHOULD identify themselves in each result's `_meta`."
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "calculator"
    );
}

#[tokio::test]
async fn tools_call_invokes_handler() {
    let mut svc = dispatcher();
    let req = JsonRpcRequest::new(
        3,
        "tools/call",
        Some(json!({ "name": "add", "arguments": {"a": 2, "b": 3}, "_meta": draft_meta() })),
    );
    let JsonRpcMessage::Response(r) = call(&mut svc, req).await else {
        panic!()
    };
    let result = r.result.unwrap();
    assert_eq!(result["content"][0]["text"], "5");
    assert_eq!(result["isError"], false);
}

/// A request with no `_meta` is a malformed envelope, not a rejected
/// version: SEP-2575 marks the fields required, so their absence is
/// invalid params. The supported list still rides in `data`, so a client
/// that simply forgot can re-issue.
#[tokio::test]
async fn missing_envelope_is_invalid_params_naming_the_field() {
    let mut svc = dispatcher();
    // tools/list without `_meta.protocolVersion`.
    let req = JsonRpcRequest::new(4, "tools/list", Some(json!({})));
    let JsonRpcMessage::Response(r) = call(&mut svc, req).await else {
        panic!()
    };
    let err = r.error.expect("should be an error");
    assert_eq!(err.code, -32602);
    let data = err.data.expect("names the missing field");
    assert_eq!(
        data["missingField"],
        "io.modelcontextprotocol/protocolVersion"
    );
    assert!(data["supported"].is_array(), "{data}");
}

/// The version is *named* but not served: that is negotiation, not a
/// malformed request, and keeps the dedicated code.
#[tokio::test]
async fn unsupported_version_yields_its_own_code_with_the_list() {
    let mut svc = dispatcher();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "1999-01-01",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let req = JsonRpcRequest::new(4, "tools/list", Some(json!({ "_meta": meta })));
    let JsonRpcMessage::Response(r) = call(&mut svc, req).await else {
        panic!()
    };
    let err = r.error.expect("should be an error");
    assert_eq!(err.code, turbomcp_core::codes::UNSUPPORTED_PROTOCOL_VERSION);
}

#[tokio::test]
async fn legacy_version_without_session_is_not_initialized() {
    let mut svc = dispatcher();
    let meta = json!({ "io.modelcontextprotocol/protocolVersion": "2025-11-25" });
    let req = JsonRpcRequest::new(5, "tools/list", Some(json!({ "_meta": meta })));
    let JsonRpcMessage::Response(r) = call(&mut svc, req).await else {
        panic!()
    };
    let err = r.error.expect("legacy request without a session must fail");
    // Not `-32002`, which these revisions allocate to resource-not-found.
    assert_eq!(err.code, turbomcp_core::codes::NO_ACTIVE_SESSION);
    assert!(err.message.contains("initialize"));
}

#[tokio::test]
async fn unknown_method_is_method_not_found() {
    let mut svc = dispatcher();
    let req = JsonRpcRequest::new(
        6,
        "tools/nonexistent",
        Some(json!({ "_meta": draft_meta() })),
    );
    let JsonRpcMessage::Response(r) = call(&mut svc, req).await else {
        panic!()
    };
    assert_eq!(r.error.unwrap().code, -32601);
}

#[tokio::test]
async fn notification_produces_no_response() {
    let mut svc = dispatcher();
    let msg: JsonRpcMessage =
        turbomcp_core::JsonRpcNotification::new("notifications/initialized", None).into();
    let out = svc.ready().await.unwrap().call(msg.into()).await.unwrap();
    assert!(out.is_none());
}

/// A server without `WithTools` must not advertise tools.
#[tokio::test]
async fn server_without_tools_omits_capability() {
    #[derive(Clone)]
    struct Bare;
    impl McpServerCore for Bare {
        fn server_info(&self) -> Implementation {
            Implementation::new("bare", "0.0.0")
        }
    }
    let mut svc = VersionDispatcher::new(Bare, MethodRouter::<Bare>::new());
    // Reuse the dispatch path directly.
    let resp = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(1, "server/discover", Some(json!({ "_meta": draft_meta() })))
                .into(),
        )
        .await
        .unwrap()
        .unwrap();
    let JsonRpcMessage::Response(r) = resp else {
        panic!()
    };
    assert!(
        r.result
            .unwrap()
            .get("capabilities")
            .unwrap()
            .get("tools")
            .is_none()
    );
}

fn _is_send<T: Send>() {}
#[test]
fn dispatcher_is_send() {
    _is_send::<VersionDispatcher<Calculator>>();
}

#[tokio::test]
async fn builder_registers_capabilities() {
    // `into_server()` (blanket) starts empty; `with_tools()` registers.
    let mut svc = Calculator.into_server().with_tools().build();
    let JsonRpcMessage::Response(r) = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(1, "server/discover", Some(json!({ "_meta": draft_meta() })))
                .into(),
        )
        .await
        .unwrap()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        r.result.unwrap()["capabilities"]["tools"]["listChanged"],
        true
    );
}

#[test]
fn builder_without_registration_has_no_capabilities() {
    let dispatcher = ServerBuilder::new(Calculator).build();
    _is_send::<VersionDispatcher<Calculator>>();
    let _ = dispatcher; // built successfully with an empty router
}

// ---- resources / prompts / completions ----------------------------------

/// A server implementing every capability trait, used to prove discover
/// advertises each one and the dispatcher routes all method families.
#[derive(Clone)]
struct Everything;

impl McpServerCore for Everything {
    fn server_info(&self) -> Implementation {
        Implementation::new("everything", "0.1.0")
    }
}

impl WithResources for Everything {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new("file://readme", "readme").with_mime_type("text/plain"),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Ok(neutral::ReadResourceResult::text(
            params.uri,
            "file contents",
        ))
    }
}

impl WithPrompts for Everything {
    async fn list_prompts(
        &self,
        _ctx: &ListPromptsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        Ok(neutral::ListPromptsResult::new(vec![
            neutral::Prompt::new("greet")
                .with_argument(neutral::PromptArgument::new("name").with_required(true)),
        ]))
    }

    async fn get_prompt(
        &self,
        _ctx: &GetPromptContext,
        params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        let name = params.arguments.get("name").cloned().unwrap_or_default();
        Ok(neutral::GetPromptResult::new(vec![
            neutral::PromptMessage::user_text(format!("Greet {name}")),
        ]))
    }
}

impl WithCompletions for Everything {
    async fn complete(
        &self,
        _ctx: &CompleteContext,
        params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        // Echo the partial value back as the single suggestion.
        Ok(neutral::CompleteResult::new(vec![params.argument.value]))
    }
}

fn everything() -> VersionDispatcher<Everything> {
    VersionDispatcher::new(
        Everything,
        MethodRouter::new()
            .with_resources()
            .with_prompts()
            .with_completions(),
    )
}

async fn call_everything(
    svc: &mut VersionDispatcher<Everything>,
    req: JsonRpcRequest,
) -> serde_json::Value {
    let JsonRpcMessage::Response(r) = svc
        .ready()
        .await
        .unwrap()
        .call(req.into())
        .await
        .unwrap()
        .expect("response")
    else {
        panic!("expected response")
    };
    r.result.expect("result")
}

#[tokio::test]
async fn discover_advertises_all_capabilities() {
    let mut svc = everything();
    let result = call_everything(
        &mut svc,
        JsonRpcRequest::new(1, "server/discover", Some(json!({ "_meta": draft_meta() }))),
    )
    .await;
    let caps = &result["capabilities"];
    assert_eq!(caps["resources"]["listChanged"], true);
    assert_eq!(caps["resources"]["subscribe"], true);
    assert_eq!(caps["prompts"]["listChanged"], true);
    assert!(caps["completions"].is_object());
    // No tools were registered → no tools capability.
    assert!(caps.get("tools").is_none());
}

#[tokio::test]
async fn resources_list_read_and_templates_route() {
    let mut svc = everything();
    let meta = json!({ "_meta": draft_meta() });

    let list = call_everything(
        &mut svc,
        JsonRpcRequest::new(2, "resources/list", Some(meta.clone())),
    )
    .await;
    assert_eq!(list["resources"][0]["uri"], "file://readme");
    assert_eq!(list["resources"][0]["mimeType"], "text/plain");

    let read = call_everything(
        &mut svc,
        JsonRpcRequest::new(
            3,
            "resources/read",
            Some(json!({ "uri": "file://readme", "_meta": draft_meta() })),
        ),
    )
    .await;
    assert_eq!(read["contents"][0]["uri"], "file://readme");
    assert_eq!(read["contents"][0]["text"], "file contents");

    // The default `list_resource_templates` answers with an empty list.
    let templates = call_everything(
        &mut svc,
        JsonRpcRequest::new(4, "resources/templates/list", Some(meta)),
    )
    .await;
    assert_eq!(templates["resourceTemplates"].as_array().unwrap().len(), 0);
    assert_eq!(templates["resultType"], "complete");
}

#[tokio::test]
async fn prompts_list_and_get_route() {
    let mut svc = everything();
    let list = call_everything(
        &mut svc,
        JsonRpcRequest::new(5, "prompts/list", Some(json!({ "_meta": draft_meta() }))),
    )
    .await;
    assert_eq!(list["prompts"][0]["name"], "greet");
    assert_eq!(list["prompts"][0]["arguments"][0]["required"], true);

    let got = call_everything(
        &mut svc,
        JsonRpcRequest::new(
            6,
            "prompts/get",
            Some(json!({ "name": "greet", "arguments": {"name": "Ada"}, "_meta": draft_meta() })),
        ),
    )
    .await;
    assert_eq!(got["messages"][0]["role"], "user");
    assert_eq!(got["messages"][0]["content"]["text"], "Greet Ada");
}

#[tokio::test]
async fn completion_complete_routes_with_ref_union() {
    let mut svc = everything();
    let result = call_everything(
        &mut svc,
        JsonRpcRequest::new(
            7,
            "completion/complete",
            Some(json!({
                "ref": { "type": "ref/prompt", "name": "greet" },
                "argument": { "name": "name", "value": "Ad" },
                "_meta": draft_meta(),
            })),
        ),
    )
    .await;
    assert_eq!(result["completion"]["values"][0], "Ad");
    assert_eq!(result["resultType"], "complete");
}

#[tokio::test]
async fn unregistered_capability_is_method_not_found() {
    // `Everything` doesn't register tools; calling a tools method 404s.
    let mut svc = everything();
    let JsonRpcMessage::Response(r) = svc
        .ready()
        .await
        .unwrap()
        .call(JsonRpcRequest::new(8, "tools/list", Some(json!({ "_meta": draft_meta() }))).into())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(r.error.unwrap().code, -32601);
}

#[tokio::test]
async fn malformed_completion_ref_is_invalid_params() {
    let mut svc = everything();
    let JsonRpcMessage::Response(r) = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(
                9,
                "completion/complete",
                Some(json!({
                    "ref": { "type": "ref/prompt" },
                    "argument": { "name": "x", "value": "" },
                    "_meta": draft_meta(),
                })),
            )
            .into(),
        )
        .await
        .unwrap()
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(r.error.unwrap().code, -32602);
}

/// A server whose tool definition is one shared `Arc`, as a `#[server]`'s is.
#[derive(Clone)]
struct Stable(std::sync::Arc<neutral::Tool>);

impl McpServerCore for Stable {
    fn server_info(&self) -> Implementation {
        Implementation::new("stable", "1")
    }
}

impl WithTools for Stable {
    async fn lookup_tool(
        &self,
        _ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<std::sync::Arc<neutral::Tool>>> {
        Ok((name == self.0.name).then(|| std::sync::Arc::clone(&self.0)))
    }

    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![(*self.0).clone()]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("ok"))
    }
}

/// A transformed tool is derived once per definition: every call's lookup
/// gets the same `Arc`, which is what the validator cache is keyed by, and
/// a new definition gets a new derivation.
#[tokio::test]
async fn a_transformed_lookup_is_derived_once_per_definition() {
    struct Describe;
    impl ToolTransform for Describe {
        fn define(&self, tool: &mut neutral::Tool) {
            tool.description = Some("amended".into());
        }
    }
    let tool = std::sync::Arc::new(neutral::Tool::new("t", json!({ "type": "object" })));
    let server = Stable(std::sync::Arc::clone(&tool));
    let router = MethodRouter::new()
        .with_tools()
        .with_tool_transform(std::sync::Arc::new(Describe));
    let lookup = |server: Stable| {
        router
            .dispatch_lookup_tool(
                server,
                ListToolsContext::new(turbomcp_core::RequestContext::test_default()),
                "t".into(),
            )
            .expect("tools are registered")
    };
    let first = lookup(server.clone()).await.unwrap().unwrap();
    let second = lookup(server).await.unwrap().unwrap();
    assert_eq!(first.description.as_deref(), Some("amended"));
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    let changed = std::sync::Arc::new(neutral::Tool::new("t", json!({ "type": "object" })));
    let third = lookup(Stable(changed)).await.unwrap().unwrap();
    assert!(!std::sync::Arc::ptr_eq(&first, &third));
    drop(tool);
}
