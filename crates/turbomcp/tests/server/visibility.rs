//! Progressive disclosure: `ServerBuilder::with_visibility`.
//!
//! The claim these guard is "hidden means unreachable". Filtering a list while
//! still answering the call would be theatre — names are guessable and the list
//! is not the only way to learn them — so every test that checks a component is
//! absent from a list also checks that calling it fails, *and* that it fails the
//! way a nonexistent component does rather than with a distinct refusal that
//! would itself disclose what is being hidden.

use std::sync::Arc;

use serde_json::{Value, json};
use turbomcp::methods::request;
use turbomcp::prelude::*;
use turbomcp::tower::{Service, ServiceExt};
use turbomcp::{
    JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, McpRequest, VersionDispatcher, Visibility,
    VisibleComponent,
};

#[derive(Clone)]
struct Catalog;

#[server(name = "catalog", version = "1.0.0")]
impl Catalog {
    #[tool(description = "Anyone may use this")]
    async fn read(&self) -> String {
        "ok".into()
    }

    #[tool(description = "Operators only", tags("internal"))]
    async fn rotate_keys(&self) -> String {
        "rotated".into()
    }

    /// Scope-gated: `#[tool(scopes(…))]` has always refused the *call*; the
    /// visibility policy is what makes the *list* agree.
    #[tool(description = "Wipe everything", scopes("admin"))]
    async fn wipe(&self) -> String {
        "wiped".into()
    }

    #[resource("catalog://public")]
    async fn public(&self) -> McpResult<String> {
        Ok("public".into())
    }

    #[resource("catalog://secret", tags("internal"))]
    async fn secret(&self) -> McpResult<String> {
        Ok("secret".into())
    }

    #[resource("catalog://vault/{+path}", tags("internal"))]
    async fn vault(&self, path: String) -> McpResult<String> {
        Ok(path)
    }

    #[prompt(tags("internal"))]
    async fn debug_prompt(&self, text: String) -> String {
        text
    }

    #[prompt]
    async fn summarize(&self, text: String) -> String {
        text
    }

    /// Answers for anything, so the only thing that can keep a hidden
    /// component's values back is the visibility gate itself.
    #[completion]
    async fn complete(&self, _p: neutral::CompleteParams) -> McpResult<neutral::CompleteResult> {
        Ok(neutral::CompleteResult::new(vec!["leaked".to_owned()]))
    }
}

// ---- harness -----------------------------------------------------------------

/// The draft path is stateless — the version and the caller's identity both
/// ride each request's `_meta`, which makes a per-caller assertion a one-liner.
const DRAFT: &str = "2026-07-28";

fn hides_internal() -> Arc<Visibility> {
    Arc::new(Visibility::new().hiding_tagged(["internal"]))
}

fn dispatcher(policy: Option<Arc<Visibility>>) -> VersionDispatcher<Catalog> {
    let builder = Catalog.into_server();
    match policy {
        Some(p) => builder.with_visibility(p).build(),
        None => builder.build(),
    }
}

/// A request as `scopes` (space-separated; empty = anonymous), with the
/// identity attached the way an authenticating transport attaches it.
fn as_caller(id: i64, method: &str, params: Value, scopes: &str) -> McpRequest {
    let mut params = params;
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": DRAFT,
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let request = McpRequest::new(JsonRpcRequest::new(id, method, Some(params)));
    if scopes.is_empty() {
        return request;
    }
    request.with(turbomcp::Identity::bearer(
        "alice",
        json!({ "scope": scopes }).as_object().unwrap().clone(),
    ))
}

async fn respond<S>(svc: &mut S, req: impl Into<McpRequest>) -> JsonRpcResponse
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let req = req.into();
    let method = req.message.method().unwrap_or_default().to_owned();
    match svc.clone().oneshot(req).await.expect("service failed") {
        Some(JsonRpcMessage::Response(r)) => r,
        other => panic!("expected a response for {method}, got {other:?}"),
    }
}

async fn result<S>(svc: &mut S, req: impl Into<McpRequest>) -> Value
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let req = req.into();
    let method = req.message.method().unwrap_or_default().to_owned();
    let r = respond(svc, req).await;
    assert!(r.error.is_none(), "{method} failed: {:?}", r.error);
    r.result.expect("a success response has a result")
}

/// The JSON-RPC error a request answered with. A hidden component is refused
/// at the protocol level, exactly as a nonexistent one is.
async fn error<S>(svc: &mut S, req: impl Into<McpRequest>) -> turbomcp::JsonRpcError
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let req = req.into();
    let method = req.message.method().unwrap_or_default().to_owned();
    let r = respond(svc, req).await;
    r.error
        .unwrap_or_else(|| panic!("{method} succeeded, expected an error: {:?}", r.result))
}

fn field(list: &Value, key: &str, name_field: &str) -> Vec<String> {
    let mut out: Vec<String> = list[key]
        .as_array()
        .unwrap_or_else(|| panic!("no `{key}` array in {list}"))
        .iter()
        .map(|e| e[name_field].as_str().unwrap_or_default().to_owned())
        .collect();
    out.sort();
    out
}

// ---- tests -------------------------------------------------------------------

/// Without a policy nothing changes — the feature is entirely opt-in, and a
/// scope-gated tool is still *listed* (and still refused on call, as always).
#[tokio::test]
async fn without_a_policy_everything_is_visible() {
    let mut svc = dispatcher(None);
    let tools = result(&mut svc, as_caller(1, request::TOOLS_LIST, json!({}), "")).await;
    assert_eq!(
        field(&tools, "tools", "name"),
        ["read", "rotate_keys", "wipe"]
    );
}

/// A tagged tool leaves the list *and* becomes uncallable — and the refusal is
/// the same one an unknown tool gets.
#[tokio::test]
async fn a_hidden_tool_is_absent_and_unreachable() {
    let mut svc = dispatcher(Some(hides_internal()));

    let tools = result(&mut svc, as_caller(1, request::TOOLS_LIST, json!({}), "")).await;
    assert_eq!(field(&tools, "tools", "name"), ["read", "wipe"]);

    let called = error(
        &mut svc,
        as_caller(
            2,
            request::TOOLS_CALL,
            json!({ "name": "rotate_keys", "arguments": {} }),
            "",
        ),
    )
    .await;

    // The same shape a name that was never declared produces, down to the code:
    // a distinct refusal would disclose the tool the policy is hiding.
    let unknown = error(
        &mut svc,
        as_caller(
            3,
            request::TOOLS_CALL,
            json!({ "name": "no_such_tool", "arguments": {} }),
            "",
        ),
    )
    .await;
    assert_eq!(called.code, unknown.code);
    assert_eq!(called.code, -32602);
    assert!(called.message.ends_with("unknown tool: rotate_keys"));
    assert!(unknown.message.ends_with("unknown tool: no_such_tool"));

    // A visible tool still works.
    let ok = result(
        &mut svc,
        as_caller(
            4,
            request::TOOLS_CALL,
            json!({ "name": "read", "arguments": {} }),
            "",
        ),
    )
    .await;
    assert_eq!(ok["content"][0]["text"], json!("ok"));
}

/// The finding this closes: `#[tool(scopes(…))]` refused the call but the tool
/// still appeared in `tools/list` for a caller who could never use it.
#[tokio::test]
async fn declared_scopes_now_filter_the_list_too() {
    let policy = Arc::new(Visibility::new().with_declared_scopes_required());
    let mut svc = dispatcher(Some(policy));

    // Unauthorized: the scope-gated tool is gone from the catalog…
    let tools = result(
        &mut svc,
        as_caller(1, request::TOOLS_LIST, json!({}), "read"),
    )
    .await;
    assert_eq!(field(&tools, "tools", "name"), ["read", "rotate_keys"]);

    // …and unreachable, as an unknown tool.
    let refused = error(
        &mut svc,
        as_caller(
            2,
            request::TOOLS_CALL,
            json!({ "name": "wipe", "arguments": {} }),
            "read",
        ),
    )
    .await;
    assert_eq!(refused.code, -32602);
    assert!(refused.message.ends_with("unknown tool: wipe"));

    // Authorized: listed and callable.
    let tools = result(
        &mut svc,
        as_caller(3, request::TOOLS_LIST, json!({}), "read admin"),
    )
    .await;
    assert_eq!(
        field(&tools, "tools", "name"),
        ["read", "rotate_keys", "wipe"]
    );
    let allowed = result(
        &mut svc,
        as_caller(
            4,
            request::TOOLS_CALL,
            json!({ "name": "wipe", "arguments": {} }),
            "read admin",
        ),
    )
    .await;
    assert_eq!(allowed["content"][0]["text"], json!("wiped"));
}

/// One policy, one dispatcher, every listable kind.
#[tokio::test]
async fn resources_templates_and_prompts_are_filtered_too() {
    let mut svc = dispatcher(Some(hides_internal()));

    let resources = result(
        &mut svc,
        as_caller(1, request::RESOURCES_LIST, json!({}), ""),
    )
    .await;
    assert_eq!(field(&resources, "resources", "uri"), ["catalog://public"]);

    let templates = result(
        &mut svc,
        as_caller(2, request::RESOURCES_TEMPLATES_LIST, json!({}), ""),
    )
    .await;
    assert!(
        templates["resourceTemplates"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{templates}"
    );

    let prompts = result(&mut svc, as_caller(3, request::PROMPTS_LIST, json!({}), "")).await;
    assert_eq!(field(&prompts, "prompts", "name"), ["summarize"]);
}

/// Reads are refused for a hidden concrete resource *and* for a URI a hidden
/// template would have produced — a template's URIs are not enumerable, so
/// checking only the concrete list would leave the whole template readable.
#[tokio::test]
async fn a_hidden_resource_and_its_templates_uris_are_not_readable() {
    let mut svc = dispatcher(Some(hides_internal()));

    for uri in ["catalog://secret", "catalog://vault/keys.txt"] {
        let r = respond(
            &mut svc,
            as_caller(1, request::RESOURCES_READ, json!({ "uri": uri }), ""),
        )
        .await;
        let error = r.error.unwrap_or_else(|| panic!("{uri} was readable"));
        assert_eq!(
            error.code,
            McpError::resource_not_found("x").jsonrpc_code(&turbomcp::ProtocolVersion::V2026_07_28),
            "reading {uri}"
        );
    }

    let ok = result(
        &mut svc,
        as_caller(
            2,
            request::RESOURCES_READ,
            json!({ "uri": "catalog://public" }),
            "",
        ),
    )
    .await;
    assert_eq!(ok["contents"][0]["text"], json!("public"));
}

/// Same guarantee for prompts.
#[tokio::test]
async fn a_hidden_prompt_is_not_gettable() {
    let mut svc = dispatcher(Some(hides_internal()));

    let hidden = respond(
        &mut svc,
        as_caller(
            1,
            request::PROMPTS_GET,
            json!({ "name": "debug_prompt", "arguments": { "text": "x" } }),
            "",
        ),
    )
    .await;
    let unknown = respond(
        &mut svc,
        as_caller(
            2,
            request::PROMPTS_GET,
            json!({ "name": "no_such_prompt", "arguments": {} }),
            "",
        ),
    )
    .await;
    let hidden = hidden.error.expect("the hidden prompt must be refused");
    let unknown = unknown.error.expect("an unknown prompt must be refused");
    assert_eq!(hidden.code, unknown.code);
    assert!(
        hidden.message.ends_with("unknown prompt: debug_prompt"),
        "{}",
        hidden.message
    );
    assert!(
        unknown.message.ends_with("unknown prompt: no_such_prompt"),
        "{}",
        unknown.message
    );

    let ok = result(
        &mut svc,
        as_caller(
            3,
            request::PROMPTS_GET,
            json!({ "name": "summarize", "arguments": { "text": "hi" } }),
            "",
        ),
    )
    .await;
    assert_eq!(ok["messages"][0]["content"]["text"], json!("hi"));
}

/// Autocomplete does not disclose a component the caller cannot see.
///
/// Completion names a prompt or a resource template, so it is as
/// reachability-bearing as `prompts/get` — and it was the one such method with
/// no visibility gate. Suggesting values for a hidden prompt's arguments
/// discloses both that it exists and what goes in it.
#[tokio::test]
async fn completion_does_not_leak_hidden_components() {
    let mut svc = dispatcher(Some(hides_internal()));

    let hidden = respond(
        &mut svc,
        as_caller(
            1,
            request::COMPLETION_COMPLETE,
            json!({
                "ref": { "type": "ref/prompt", "name": "debug_prompt" },
                "argument": { "name": "text", "value": "" }
            }),
            "",
        ),
    )
    .await;
    let unknown = respond(
        &mut svc,
        as_caller(
            2,
            request::COMPLETION_COMPLETE,
            json!({
                "ref": { "type": "ref/prompt", "name": "no_such_prompt" },
                "argument": { "name": "text", "value": "" }
            }),
            "",
        ),
    )
    .await;
    let hidden = hidden.error.expect("a hidden prompt must not autocomplete");
    assert_eq!(
        hidden.code,
        unknown.error.map_or(hidden.code, |e| e.code),
        "hidden must be indistinguishable from absent"
    );
    assert!(
        hidden.message.ends_with("unknown prompt: debug_prompt"),
        "{}",
        hidden.message
    );

    // A hidden resource *template* is the other half of the same leak.
    let hidden_template = respond(
        &mut svc,
        as_caller(
            3,
            request::COMPLETION_COMPLETE,
            json!({
                "ref": { "type": "ref/resource", "uri": "catalog://vault/{+path}" },
                "argument": { "name": "path", "value": "" }
            }),
            "",
        ),
    )
    .await;
    assert!(
        hidden_template.error.is_some(),
        "a hidden template must not autocomplete"
    );

    // A visible prompt still completes.
    let ok = result(
        &mut svc,
        as_caller(
            4,
            request::COMPLETION_COMPLETE,
            json!({
                "ref": { "type": "ref/prompt", "name": "summarize" },
                "argument": { "name": "text", "value": "" }
            }),
            "",
        ),
    )
    .await;
    assert_eq!(ok["completion"]["values"][0], json!("leaked"));
}

/// The escape hatch v3's leaking session map should have been: a policy is a
/// function of `(component, request)`, so per-caller state is the deployment's
/// to store and to expire.
#[tokio::test]
async fn a_custom_policy_sees_the_whole_request() {
    // "Unlock `rotate_keys` only for callers whose identity says so" — the
    // shape of progressive disclosure, with no framework-owned map.
    let policy = Arc::new(|c: &VisibleComponent<'_>| {
        c.id != "rotate_keys" || c.request.identity.subject() == Some("alice")
    });
    let mut svc = Catalog.into_server().with_visibility(policy).build();

    let anon = result(&mut svc, as_caller(1, request::TOOLS_LIST, json!({}), "")).await;
    assert_eq!(field(&anon, "tools", "name"), ["read", "wipe"]);

    let alice = result(
        &mut svc,
        as_caller(2, request::TOOLS_LIST, json!({}), "any"),
    )
    .await;
    assert_eq!(
        field(&alice, "tools", "name"),
        ["read", "rotate_keys", "wipe"]
    );
}

/// The policy applies on every protocol revision, since it runs on the neutral
/// result before the wire conversion.
#[tokio::test]
async fn filtering_happens_on_every_revision() {
    let mut svc = turbomcp::LegacySessionAdapter::new(dispatcher(Some(hides_internal())));
    for version in ["2025-06-18", "2025-11-25"] {
        let init = result(
            &mut svc,
            JsonRpcRequest::new(
                1,
                request::INITIALIZE,
                Some(json!({
                    "protocolVersion": version,
                    "capabilities": {},
                    "clientInfo": { "name": "t", "version": "1" },
                })),
            ),
        )
        .await;
        assert_eq!(init["protocolVersion"], json!(version));

        let tools = result(
            &mut svc,
            JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
        )
        .await;
        assert_eq!(
            field(&tools, "tools", "name"),
            ["read", "wipe"],
            "not filtered on {version}"
        );
    }
}

/// A `2025-11-25` session on a server with Tasks on. Its `tools/list` used to
/// go through a separate function that never applied the policy, so every
/// hidden tool was listed in full.
async fn tasks_session()
-> impl Service<McpRequest, Response = Option<JsonRpcMessage>, Error = turbomcp::ProtocolError> + Clone
{
    let mut svc = turbomcp::LegacySessionAdapter::new(
        Catalog
            .into_server()
            .with_tasks()
            .with_visibility(hides_internal())
            .build(),
    );
    result(
        &mut svc,
        JsonRpcRequest::new(
            1,
            request::INITIALIZE,
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "t", "version": "1" },
            })),
        ),
    )
    .await;
    svc
}

#[tokio::test]
async fn with_tasks_on_the_2025_11_25_list_is_still_filtered() {
    let mut svc = tasks_session().await;
    let tools = result(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    assert_eq!(field(&tools, "tools", "name"), ["read", "wipe"]);
    for tool in tools["tools"].as_array().unwrap() {
        assert_eq!(
            tool["execution"]["taskSupport"], "optional",
            "Tasks on and no tool opting in individually: every tool may be a task"
        );
    }
}

/// Subscribing never checks existence, so an unknown URI succeeds. A hidden
/// one used to be refused, which told the caller it exists.
#[tokio::test]
async fn subscribing_to_a_hidden_resource_answers_as_an_unknown_one_does() {
    let mut svc = tasks_session().await;
    for (id, uri) in [(2, "catalog://secret"), (3, "catalog://no-such-thing")] {
        let answer = result(
            &mut svc,
            JsonRpcRequest::new(
                id,
                request::RESOURCES_SUBSCRIBE,
                Some(json!({ "uri": uri })),
            ),
        )
        .await;
        assert_eq!(answer, json!({}), "{uri}");
    }
}

/// "Invalid prompt name: `-32602`" is a fact about the server. It used to hold
/// only when a visibility policy happened to be installed.
#[tokio::test]
async fn completing_an_unknown_ref_is_refused_with_or_without_a_policy() {
    for policy in [None, Some(hides_internal())] {
        let mut svc = dispatcher(policy);
        let unknown_prompt = error(
            &mut svc,
            as_caller(
                1,
                request::COMPLETION_COMPLETE,
                json!({
                    "ref": { "type": "ref/prompt", "name": "no_such_prompt" },
                    "argument": { "name": "text", "value": "" }
                }),
                "",
            ),
        )
        .await;
        assert_eq!(unknown_prompt.code, -32602);

        let unknown_template = error(
            &mut svc,
            as_caller(
                2,
                request::COMPLETION_COMPLETE,
                json!({
                    "ref": { "type": "ref/resource", "uri": "catalog://nowhere/{x}" },
                    "argument": { "name": "x", "value": "" }
                }),
                "",
            ),
        )
        .await;
        assert_eq!(unknown_template.code, -32602);
    }

    // And a hidden template is refused with exactly that answer.
    let mut svc = dispatcher(Some(hides_internal()));
    let hidden = error(
        &mut svc,
        as_caller(
            3,
            request::COMPLETION_COMPLETE,
            json!({
                "ref": { "type": "ref/resource", "uri": "catalog://vault/{+path}" },
                "argument": { "name": "path", "value": "" }
            }),
            "",
        ),
    )
    .await;
    let unknown = error(
        &mut svc,
        as_caller(
            4,
            request::COMPLETION_COMPLETE,
            json!({
                "ref": { "type": "ref/resource", "uri": "catalog://nowhere/{+path}" },
                "argument": { "name": "path", "value": "" }
            }),
            "",
        ),
    )
    .await;
    assert_eq!(hidden.code, unknown.code);
    assert_eq!(
        hidden
            .message
            .replace("catalog://vault", "catalog://nowhere"),
        unknown.message
    );
}

/// Two templates with one shape: a public one whose capture is typed, and a
/// hidden one that takes any string.
#[derive(Clone)]
struct Users;

#[server(name = "users", version = "1.0.0")]
impl Users {
    #[resource("users://{id}")]
    async fn by_id(&self, id: u64) -> McpResult<String> {
        Ok(format!("user #{id}"))
    }

    #[resource("users://{name}", tags("internal"))]
    async fn by_name(&self, name: String) -> McpResult<String> {
        Ok(format!("internal record for {name}"))
    }
}

/// Visibility judges the template that will serve the read. A URI whose
/// capture doesn't parse for the public template is the hidden template's,
/// so it is refused as unknown rather than served by the hidden handler.
#[tokio::test]
async fn the_template_judged_is_the_template_that_serves_the_read() {
    let mut svc = Users
        .into_server()
        .with_visibility(hides_internal())
        .build();

    let public = result(
        &mut svc,
        as_caller(
            1,
            request::RESOURCES_READ,
            json!({ "uri": "users://42" }),
            "",
        ),
    )
    .await;
    assert_eq!(public["contents"][0]["text"], json!("user #42"));

    let hidden = error(
        &mut svc,
        as_caller(
            2,
            request::RESOURCES_READ,
            json!({ "uri": "users://alice" }),
            "",
        ),
    )
    .await;
    assert_eq!(
        hidden.code,
        McpError::resource_not_found("x").jsonrpc_code(&turbomcp::ProtocolVersion::V2026_07_28),
    );
    assert!(!hidden.message.contains("internal record"), "{hidden:?}");

    // Without the policy the same URI reaches the string template, which
    // is what the policy above withheld.
    let mut open = Users.into_server().build();
    let served = result(
        &mut open,
        as_caller(
            3,
            request::RESOURCES_READ,
            json!({ "uri": "users://alice" }),
            "",
        ),
    )
    .await;
    assert_eq!(
        served["contents"][0]["text"],
        json!("internal record for alice")
    );
}
