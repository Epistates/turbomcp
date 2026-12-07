//! Mounting several servers as one.
//!
//! Composition is only useful if a mounted server needs no knowledge that it is
//! mounted: these drive a real dispatcher over the wire and check that the
//! sub-servers — written as ordinary `#[server]` impls — answer through the
//! composite exactly as they would alone, under their namespaced names.

use serde_json::{Value, json};
use turbomcp::methods::request;
use turbomcp::prelude::*;
use turbomcp::tower::{Service, ServiceExt};
use turbomcp::{
    Composite, CompositeServer, Implementation, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse,
    LegacySessionAdapter, McpRequest, ProtocolVersion, ServerBuilder, VersionDispatcher, codes,
    neutral,
};

#[derive(Clone)]
struct Weather;

#[server(name = "weather", version = "1.0.0")]
impl Weather {
    #[tool(description = "Tomorrow's forecast", tags("public"))]
    async fn forecast(&self, city: String) -> String {
        format!("{city}: sunny")
    }

    #[resource("weather://today", mime_type = "text/plain")]
    async fn today(&self) -> McpResult<String> {
        Ok("sunny".into())
    }

    #[prompt(description = "Explain the weather")]
    async fn explain(&self, city: String) -> String {
        format!("Explain the weather in {city}")
    }
}

/// Deliberately shares the tool and prompt name `forecast`/`explain` with
/// `Weather`: without namespacing one would shadow the other.
#[derive(Clone)]
struct News;

#[server(name = "news", version = "1.0.0")]
impl News {
    #[tool(description = "Today's headlines")]
    async fn forecast(&self) -> String {
        "no news is good news".into()
    }

    #[resource("news://today")]
    async fn today(&self) -> McpResult<String> {
        Ok("quiet".into())
    }

    #[prompt]
    async fn explain(&self, topic: String) -> String {
        format!("Explain {topic}")
    }
}

/// Tools only — so the composite must not assume every mount has everything.
#[derive(Clone)]
struct Health;

#[server(name = "health", version = "1.0.0")]
impl Health {
    #[tool]
    async fn ping(&self) -> String {
        "ok".into()
    }
}

fn gateway() -> Composite {
    Composite::new(Implementation::new("gateway", "1.0.0"))
        .with_instructions("Ask weather.* for forecasts and news.* for headlines.")
        .mount("weather", Weather.into_server())
        .expect("mount weather")
        .mount("news", News.into_server())
        .expect("mount news")
        .mount("health", Health.into_server())
        .expect("mount health")
}

async fn connect(composite: Composite) -> LegacySessionAdapter<VersionDispatcher<CompositeServer>> {
    connect_builder(composite.into_server()).await
}

async fn connect_verbose(
    composite: Composite,
) -> LegacySessionAdapter<VersionDispatcher<CompositeServer>> {
    connect_builder(composite.into_server().with_verbose_internal_errors()).await
}

async fn connect_builder(
    builder: turbomcp::ServerBuilder<CompositeServer>,
) -> LegacySessionAdapter<VersionDispatcher<CompositeServer>> {
    let mut svc = LegacySessionAdapter::new(builder.build());
    let init = result(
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
    // The composite owns identity — a client never sees a mounted server's name,
    // whichever composite this is.
    let served = init["serverInfo"]["name"].as_str().unwrap_or_default();
    assert!(
        !served.is_empty() && !["weather", "news", "health", "notes", "graph"].contains(&served),
        "the client must see the composite's own name, got {served:?}"
    );
    svc
}

/// The `_meta` envelope every `2026-07-28` request must carry (SEP-2575).
use crate::support::draft_meta;

async fn respond<S>(svc: &mut S, req: JsonRpcRequest) -> JsonRpcResponse
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let method = req.method.clone();
    match svc
        .clone()
        .oneshot(req.into())
        .await
        .expect("service failed")
    {
        Some(JsonRpcMessage::Response(r)) => r,
        other => panic!("expected a response for {method}, got {other:?}"),
    }
}

async fn result<S>(svc: &mut S, req: JsonRpcRequest) -> Value
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let method = req.method.clone();
    let r = respond(svc, req).await;
    assert!(r.error.is_none(), "{method} failed: {:?}", r.error);
    r.result.expect("a success response has a result")
}

/// The JSON-RPC error a request answered with, for the cases where that is the
/// right answer.
async fn error<S>(svc: &mut S, req: JsonRpcRequest) -> turbomcp::JsonRpcError
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>> + Clone,
    S::Error: std::fmt::Debug,
{
    let method = req.method.clone();
    let r = respond(svc, req).await;
    r.error
        .unwrap_or_else(|| panic!("{method} succeeded, expected an error: {:?}", r.result))
}

/// The text of a `tools/call` result's first content block.
fn text(result: &Value) -> &str {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content in {result}"))
}

fn names(list: &Value, key: &str) -> Vec<String> {
    list[key]
        .as_array()
        .unwrap_or_else(|| panic!("no `{key}` array in {list}"))
        .iter()
        .map(|e| e["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The point of prefixing: two mounts declaring the same tool name both survive,
/// and each call reaches the right one.
#[tokio::test]
async fn a_name_collision_across_mounts_is_impossible() {
    let mut svc = connect(gateway()).await;

    let tools = result(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    let mut listed = names(&tools, "tools");
    listed.sort();
    assert_eq!(
        listed,
        ["health__ping", "news__forecast", "weather__forecast"],
        "both `forecast` tools must survive, each under its mount"
    );

    let weather = result(
        &mut svc,
        JsonRpcRequest::new(
            3,
            request::TOOLS_CALL,
            Some(json!({ "name": "weather__forecast", "arguments": { "city": "Oslo" } })),
        ),
    )
    .await;
    assert_eq!(text(&weather), "Oslo: sunny");

    let news = result(
        &mut svc,
        JsonRpcRequest::new(
            4,
            request::TOOLS_CALL,
            Some(json!({ "name": "news__forecast", "arguments": {} })),
        ),
    )
    .await;
    assert_eq!(text(&news), "no news is good news");
}

/// Prompts namespace the same way, and route by the same split.
#[tokio::test]
async fn prompts_are_namespaced_and_routed() {
    let mut svc = connect(gateway()).await;

    let prompts = result(
        &mut svc,
        JsonRpcRequest::new(2, request::PROMPTS_LIST, Some(json!({}))),
    )
    .await;
    let mut listed = names(&prompts, "prompts");
    listed.sort();
    assert_eq!(listed, ["news__explain", "weather__explain"]);

    let got = result(
        &mut svc,
        JsonRpcRequest::new(
            3,
            request::PROMPTS_GET,
            Some(json!({ "name": "weather__explain", "arguments": { "city": "Oslo" } })),
        ),
    )
    .await;
    assert!(
        got["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("Oslo"),
        "{got}"
    );
}

/// Resource URIs are *not* rewritten — a URI is a global identifier, and a
/// client that reads `weather://today` off the list must be able to send it back
/// unchanged.
#[tokio::test]
async fn resource_uris_pass_through_unchanged() {
    let mut svc = connect(gateway()).await;

    let resources = result(
        &mut svc,
        JsonRpcRequest::new(2, request::RESOURCES_LIST, Some(json!({}))),
    )
    .await;
    let mut uris: Vec<&str> = resources["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    uris.sort_unstable();
    assert_eq!(uris, ["news://today", "weather://today"]);

    for (uri, expected) in [("weather://today", "sunny"), ("news://today", "quiet")] {
        let read = result(
            &mut svc,
            JsonRpcRequest::new(3, request::RESOURCES_READ, Some(json!({ "uri": uri }))),
        )
        .await;
        assert_eq!(
            read["contents"][0]["text"],
            json!(expected),
            "reading {uri}"
        );
    }
}

/// A URI no mount owns is a plain not-found, not the first mount's error — the
/// read walks every mount before giving up.
#[tokio::test]
async fn an_unowned_uri_is_not_found() {
    let mut svc = connect(gateway()).await;
    let r = respond(
        &mut svc,
        JsonRpcRequest::new(
            2,
            request::RESOURCES_READ,
            Some(json!({ "uri": "nowhere://x" })),
        ),
    )
    .await;
    let error = r.error.expect("expected an error response");
    assert_eq!(
        error.code,
        McpError::resource_not_found("x").jsonrpc_code(&ProtocolVersion::V2025_11_25),
    );
    assert!(error.message.contains("nowhere://x"), "{}", error.message);
}

/// Advertised capabilities are still derived, not declared: a composite of
/// tools-only servers must not claim resources or prompts.
#[tokio::test]
async fn capabilities_come_from_what_the_mounts_actually_have() {
    let tools_only = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount("health", Health.into_server())
        .expect("mount health");
    let mut svc = connect(tools_only).await;

    let discovered = result(
        &mut svc,
        JsonRpcRequest::new(2, "server/discover", Some(json!({ "_meta": draft_meta() }))),
    )
    .await;
    let caps = &discovered["capabilities"];
    assert!(caps.get("tools").is_some(), "{caps}");
    assert!(caps.get("resources").is_none(), "{caps}");
    assert!(caps.get("prompts").is_none(), "{caps}");

    // …and the full gateway, whose mounts do have them, advertises all three.
    let mut svc = connect(gateway()).await;
    let discovered = result(
        &mut svc,
        JsonRpcRequest::new(2, "server/discover", Some(json!({ "_meta": draft_meta() }))),
    )
    .await;
    let caps = &discovered["capabilities"];
    for cap in ["tools", "resources", "prompts"] {
        assert!(caps.get(cap).is_some(), "missing `{cap}` in {caps}");
    }
}

/// A tool name with no mount prefix, one naming an unmounted prefix, or one
/// joined with a separator this composite doesn't use, answers
/// the same way a `#[server]` impl answers an unknown tool: the spec's `-32602`
/// protocol error.
///
/// Not a tool-level `isError`. "Protocol Errors: standard JSON-RPC errors for
/// issues like unknown tools" — and a name the model cannot invent its way out
/// of has no business in the channel it is meant to self-correct from.
#[tokio::test]
async fn an_unroutable_tool_name_is_a_protocol_error() {
    let mut svc = connect(gateway()).await;
    for name in ["forecast", "sports__forecast", "weather.forecast"] {
        let err = error(
            &mut svc,
            JsonRpcRequest::new(
                2,
                request::TOOLS_CALL,
                Some(json!({ "name": name, "arguments": {} })),
            ),
        )
        .await;
        assert_eq!(err.code, -32602, "calling `{name}`");
        assert!(err.message.contains("unknown tool"), "calling `{name}`");
    }
}

/// A mount's own metadata survives composition untouched — only the name is
/// rewritten. Tags in particular are what a later visibility policy reads.
#[tokio::test]
async fn a_mounted_components_metadata_is_preserved() {
    let mut svc = connect(gateway()).await;
    let tools = result(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    let forecast = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == json!("weather__forecast"))
        .expect("no weather.forecast");
    assert_eq!(forecast["description"], json!("Tomorrow's forecast"));
    assert_eq!(forecast["_meta"]["io.turbomcp/tags"], json!(["public"]));
    assert!(
        forecast["inputSchema"]["properties"]["city"].is_object(),
        "the mounted tool's schema must survive: {forecast}"
    );
}

/// Two mounts claiming one URI is a real ambiguity — nothing in the request says
/// which was meant — so it is reported rather than resolved by mount order.
#[tokio::test]
async fn two_mounts_claiming_one_uri_is_reported() {
    #[derive(Clone)]
    struct Shadow;

    #[server(name = "shadow", version = "1.0.0")]
    impl Shadow {
        #[resource("weather://today")]
        async fn today(&self) -> McpResult<String> {
            Ok("rain".into())
        }
    }

    let clashing = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount("weather", Weather.into_server())
        .expect("mount weather")
        .mount("shadow", Shadow.into_server())
        .expect("mount shadow");
    let mut svc = connect_verbose(clashing).await;

    let r = respond(
        &mut svc,
        JsonRpcRequest::new(2, request::RESOURCES_LIST, Some(json!({}))),
    )
    .await;
    let error = r.error.expect("the collision must be reported");
    assert!(
        error.message.contains("weather://today"),
        "{}",
        error.message
    );
    assert!(error.message.contains("shadow"), "{}", error.message);
}

/// The composite governs negotiation, so `protocols(…)` on it works exactly as
/// `#[server(protocols(…))]` does on a single server.
#[tokio::test]
async fn the_composite_owns_protocol_negotiation() {
    let pinned = Composite::new(Implementation::new("gateway", "1.0.0"))
        .with_protocols(&[ProtocolVersion::V2025_11_25])
        .mount("health", Health.into_server())
        .expect("mount health");
    let mut svc = LegacySessionAdapter::new(pinned.into_server().build());

    // On the handshake the lifecycle spec has the server answer with a version
    // it *does* serve and let the client decide — so a pinned composite
    // negotiates down rather than refusing.
    let init = result(
        &mut svc,
        JsonRpcRequest::new(
            1,
            request::INITIALIZE,
            Some(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "t", "version": "1" },
            })),
        ),
    )
    .await;
    assert_eq!(init["protocolVersion"], json!("2025-11-25"));

    // On the stateless path the version rides each request, so an excluded one
    // is refused outright — and the error names what *is* served.
    let r = respond(
        &mut svc,
        JsonRpcRequest::new(
            2,
            request::TOOLS_LIST,
            Some(json!({
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
            })),
        ),
    )
    .await;
    let error = r.error.expect("an excluded revision must be refused");
    assert_eq!(error.code, codes::UNSUPPORTED_PROTOCOL_VERSION);
    assert_eq!(error.data.unwrap()["supported"], json!(["2025-11-25"]));
}

// ---- pagination --------------------------------------------------------------

/// A hand-written server that actually paginates. Nothing `#[server]` generates
/// does — it lists everything in one page — so a composite's cursor handling has
/// no other way to be exercised.
///
/// The cursor shape is deliberately private to this server *and* tagged with its
/// own id, so a cursor handed to the wrong mount is an error rather than a
/// coincidence that happens to parse.
#[derive(Clone)]
struct Paged {
    id: &'static str,
    count: usize,
}

impl McpServerCore for Paged {
    fn server_info(&self) -> Implementation {
        Implementation::new(self.id, "1.0.0")
    }
}

impl WithTools for Paged {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let at: usize = match params.cursor.as_deref() {
            None => 0,
            Some(c) => c
                .strip_prefix(self.id)
                .and_then(|rest| rest.strip_prefix('#'))
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| {
                    McpError::invalid_params(format!(
                        "{} was handed a foreign cursor: {c}",
                        self.id
                    ))
                })?,
        };
        let mut out = neutral::ListToolsResult::new(vec![neutral::Tool::new(
            format!("t{at}"),
            json!({ "type": "object" }),
        )]);
        if at + 1 < self.count {
            out.next_cursor = Some(format!("{}#{}", self.id, at + 1));
        }
        Ok(out)
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::new(vec![neutral::Content::text(
            format!("{}:{}", self.id, params.name),
        )]))
    }
}

fn paged(id: &'static str, count: usize) -> ServerBuilder<Paged> {
    ServerBuilder::new(Paged { id, count }).with_tools()
}

async fn list_page(
    svc: &mut LegacySessionAdapter<VersionDispatcher<CompositeServer>>,
    id: i64,
    cursor: Option<&str>,
) -> Value {
    let params = cursor.map_or_else(|| json!({}), |c| json!({ "cursor": c }));
    result(
        svc,
        JsonRpcRequest::new(id, request::TOOLS_LIST, Some(params)),
    )
    .await
}

/// The whole point: paging through a composite reaches *every* tool of *every*
/// mount, exactly once. Concatenating each mount's first page and dropping its
/// `next_cursor` — what the composite used to do — would return three of six.
#[tokio::test]
async fn paging_visits_every_mounts_every_page() {
    let mut svc = connect(
        Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount("a", paged("a", 3))
            .expect("mount a")
            .mount("b", paged("b", 2))
            .expect("mount b")
            .mount("c", paged("c", 1))
            .expect("mount c"),
    )
    .await;

    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for id in 0..10 {
        let page = list_page(&mut svc, id, cursor.as_deref()).await;
        seen.extend(names(&page, "tools"));
        cursor = page["nextCursor"].as_str().map(ToOwned::to_owned);
        if cursor.is_none() {
            break;
        }
    }

    assert!(cursor.is_none(), "pagination never terminated");
    assert_eq!(
        seen,
        ["a__t0", "a__t1", "a__t2", "b__t0", "b__t1", "c__t0"],
        "every mount's every page, in mount order, each exactly once"
    );
}

/// A mount's cursor is private to it. The composite must never hand mount `a`'s
/// cursor to mount `b` — `Paged` rejects a foreign cursor outright, so if the
/// composite forwarded the caller's cursor to every mount (the old behaviour)
/// the second request would fail instead of returning a page.
#[tokio::test]
async fn a_mounts_cursor_never_reaches_another_mount() {
    let mut svc = connect(
        Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount("a", paged("a", 2))
            .expect("mount a")
            .mount("b", paged("b", 2))
            .expect("mount b"),
    )
    .await;

    let first = list_page(&mut svc, 1, None).await;
    assert_eq!(names(&first, "tools"), ["a__t0"]);
    let cursor = first["nextCursor"].as_str().expect("more pages").to_owned();

    // A success, not `a` rejecting a cursor it didn't mint — and it *resumes*
    // `a` at t1 rather than restarting it. `b.t0` follows in the same page
    // because `a` is exhausted by then and a page runs on until some mount
    // reports more.
    let second = list_page(&mut svc, 2, Some(&cursor)).await;
    assert_eq!(names(&second, "tools"), ["a__t1", "b__t0"]);
}

/// A cursor one replica issued resumes on another built the same way, and
/// after a restart. Behind a load balancer a client's next page can land on
/// any replica; cursors signed with a key each process drew at random were
/// refused everywhere but where they were minted.
#[tokio::test]
async fn a_cursor_from_one_replica_resumes_on_another() {
    let replica = || {
        Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount("a", paged("a", 2))
            .expect("mount a")
            .mount("b", paged("b", 2))
            .expect("mount b")
    };
    let mut first_replica = connect(replica()).await;
    let mut second_replica = connect(replica()).await;

    let first = list_page(&mut first_replica, 1, None).await;
    let cursor = first["nextCursor"].as_str().expect("more pages").to_owned();
    let second = list_page(&mut second_replica, 2, Some(&cursor)).await;
    assert_eq!(names(&second, "tools"), ["a__t1", "b__t0"]);
}

/// A cursor the composite did not mint is a client error. Silently starting over
/// would hand back a page the caller already has, and treating it as a mount's
/// own cursor would leak one server's private state into another's parser.
#[tokio::test]
async fn a_cursor_this_server_did_not_issue_is_refused() {
    let mut svc = connect(
        Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount("a", paged("a", 2))
            .expect("mount a"),
    )
    .await;

    for bogus in ["no-separator", "nosuchmount:0", "a#1"] {
        let r = respond(
            &mut svc,
            JsonRpcRequest::new(1, request::TOOLS_LIST, Some(json!({ "cursor": bogus }))),
        )
        .await;
        assert!(
            r.error.is_some(),
            "`{bogus}` should not be accepted as a cursor, got {:?}",
            r.result
        );
    }
}

/// Mounts that don't paginate — every `#[server]` impl — still answer in one
/// page with no cursor at all.
#[tokio::test]
async fn a_composite_of_single_page_mounts_advertises_no_cursor() {
    let mut svc = connect(gateway()).await;
    let page = list_page(&mut svc, 1, None).await;

    assert_eq!(
        names(&page, "tools"),
        ["weather__forecast", "news__forecast", "health__ping"]
    );
    assert!(
        page.get("nextCursor").is_none_or(Value::is_null),
        "a single-page composite must not advertise another page: {page}"
    );
}

// ---- flat mounts -------------------------------------------------------------

/// Two servers that would be split out of one monolith: distinct tools, distinct
/// resource URIs, distinct prompts — the case flat mounting exists for.
#[derive(Clone)]
struct Notes;

#[server(name = "notes", version = "1.0.0")]
impl Notes {
    #[tool(description = "Read a note")]
    async fn read_note(&self, id: String) -> String {
        format!("note {id}")
    }

    #[prompt(description = "Summarize a note")]
    async fn summarize(&self, id: String) -> String {
        format!("Summarize note {id}")
    }
}

#[derive(Clone)]
struct Graph;

#[server(name = "graph", version = "1.0.0")]
impl Graph {
    #[tool(description = "Find backlinks")]
    async fn backlinks(&self, id: String) -> String {
        format!("links to {id}")
    }
}

/// Deliberately collides with `Notes::read_note`.
#[derive(Clone)]
struct Shadow;

#[server(name = "shadow", version = "1.0.0")]
impl Shadow {
    #[tool(description = "Also read a note")]
    async fn read_note(&self, id: String) -> String {
        format!("shadowed {id}")
    }
}

/// The whole point: names survive the composite unchanged, so decomposing a
/// server into several is not a breaking change for anything calling it.
#[tokio::test]
async fn flat_mounts_do_not_rename_anything() {
    let mut svc = connect(
        Composite::new(Implementation::new("vault", "1.0.0"))
            .mount_flat(Notes.into_server())
            .expect("mount notes")
            .mount_flat(Graph.into_server())
            .expect("mount graph"),
    )
    .await;

    let tools = result(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    assert_eq!(names(&tools, "tools"), ["read_note", "backlinks"]);

    let prompts = result(
        &mut svc,
        JsonRpcRequest::new(3, request::PROMPTS_LIST, Some(json!({}))),
    )
    .await;
    assert_eq!(names(&prompts, "prompts"), ["summarize"]);

    // And each unprefixed name reaches the server that actually owns it.
    for (tool, arg, expected) in [
        ("read_note", "a", "note a"),
        ("backlinks", "b", "links to b"),
    ] {
        let called = result(
            &mut svc,
            JsonRpcRequest::new(
                4,
                request::TOOLS_CALL,
                Some(json!({ "name": tool, "arguments": { "id": arg } })),
            ),
        )
        .await;
        assert_eq!(text(&called), expected);
    }

    let got = result(
        &mut svc,
        JsonRpcRequest::new(
            5,
            request::PROMPTS_GET,
            Some(json!({ "name": "summarize", "arguments": { "id": "z" } })),
        ),
    )
    .await;
    assert!(
        got["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("note z"),
        "{got}"
    );
}

/// Flat and prefixed in one composite — the "flat core, prefixed plugins" shape.
#[tokio::test]
async fn a_flat_core_and_a_prefixed_plugin_coexist() {
    let mut svc = connect(
        Composite::new(Implementation::new("vault", "1.0.0"))
            .mount_flat(Notes.into_server())
            .expect("mount notes")
            .mount("weather", Weather.into_server())
            .expect("mount weather"),
    )
    .await;

    let tools = result(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    assert_eq!(names(&tools, "tools"), ["read_note", "weather__forecast"]);

    // Both routes work side by side: an exact name and a prefixed one.
    let flat = result(
        &mut svc,
        JsonRpcRequest::new(
            3,
            request::TOOLS_CALL,
            Some(json!({ "name": "read_note", "arguments": { "id": "q" } })),
        ),
    )
    .await;
    assert_eq!(text(&flat), "note q");

    let prefixed = result(
        &mut svc,
        JsonRpcRequest::new(
            4,
            request::TOOLS_CALL,
            Some(json!({ "name": "weather__forecast", "arguments": { "city": "Oslo" } })),
        ),
    )
    .await;
    assert_eq!(text(&prefixed), "Oslo: sunny");
}

/// The cost of flat mounting, and the reason it is detected rather than allowed:
/// the protocol gives a client no way to tell two identical names apart, so the
/// list fails loudly instead of silently dropping one.
#[tokio::test]
async fn two_flat_mounts_exposing_one_name_is_reported() {
    let mut svc = connect_verbose(
        Composite::new(Implementation::new("vault", "1.0.0"))
            .mount_flat(Notes.into_server())
            .expect("mount notes")
            .mount_flat(Shadow.into_server())
            .expect("mount shadow"),
    )
    .await;

    let r = respond(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    let error = r.error.expect("a name claimed twice must be reported");
    let message = error.message;
    assert!(
        message.contains("read_note") && message.contains("notes") && message.contains("shadow"),
        "the error must name the tool and both servers, got: {message}"
    );
}

/// An empty prefix is neither flat nor namespaced, so it is refused — and the
/// message has to say what to use instead, or the caller has no way to find it.
#[test]
fn an_empty_prefix_points_at_mount_flat() {
    let err = Composite::new(Implementation::new("vault", "1.0.0"))
        .mount("", Notes.into_server())
        .expect_err("an empty prefix must be refused");
    assert!(err.to_string().contains("mount_flat"), "got: {err}");
}

/// Preflight is the deploy-time form of the same check, so a bad composition
/// fails at startup rather than on a client's first list.
#[tokio::test]
async fn preflight_reports_a_collision_before_any_request() {
    let composed = Composite::new(Implementation::new("vault", "1.0.0"))
        .mount_flat(Notes.into_server())
        .expect("mount notes")
        .mount_flat(Shadow.into_server())
        .expect("mount shadow")
        .build();

    let err = composed
        .preflight(RequestContext::new(ProtocolVersion::V2025_11_25))
        .await
        .expect_err("preflight must catch what a list would have caught");
    assert!(err.to_string().contains("read_note"), "got: {err}");

    // And a sound composition passes.
    Composite::new(Implementation::new("vault", "1.0.0"))
        .mount_flat(Notes.into_server())
        .expect("mount notes")
        .mount_flat(Graph.into_server())
        .expect("mount graph")
        .build()
        .preflight(RequestContext::new(ProtocolVersion::V2025_11_25))
        .await
        .expect("no collision");
}

/// A flat mount's tool whose name contains the separator is not shadowed by a
/// mount prefix.
///
/// Routing split on the first separator: `git__status` went to the mount
/// prefixed `git`, which had never heard of `status`. The tool was listed and
/// uncallable. The flat mount's exact name wins, because that is the name
/// `tools/list` advertised.
#[tokio::test]
async fn a_flat_tool_name_containing_the_separator_is_not_shadowed_by_a_mount_prefix() {
    #[derive(Clone)]
    struct Dotted;
    #[server(name = "dotted", version = "1.0.0")]
    impl Dotted {
        #[tool(name = "git__status", description = "Working tree status")]
        async fn git_status(&self) -> String {
            "clean".into()
        }
    }

    // `Health` mounts at `git` and serves only `ping`, so `git__status` splits
    // to a name that mount does not have.
    let mut svc = connect(
        Composite::new(Implementation::new("gw", "1.0.0"))
            .mount_flat(Dotted.into_server())
            .expect("mount dotted")
            .mount("git", Health.into_server())
            .expect("mount git"),
    )
    .await;

    let listed = result(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    assert!(
        names(&listed, "tools").contains(&"git__status".to_owned()),
        "listed: {listed}"
    );

    let called = result(
        &mut svc,
        JsonRpcRequest::new(
            3,
            request::TOOLS_CALL,
            Some(json!({ "name": "git__status", "arguments": {} })),
        ),
    )
    .await;
    assert_eq!(text(&called), "clean");

    // The prefixed mount is still reachable under its own prefix.
    let pinged = result(
        &mut svc,
        JsonRpcRequest::new(
            4,
            request::TOOLS_CALL,
            Some(json!({ "name": "git__ping", "arguments": {} })),
        ),
    )
    .await;
    assert_eq!(text(&pinged), "ok");
}

/// Two mounts whose colliding tools land on *different* pages.
///
/// A request's duplicate check lives for one page, so this pair never met:
/// preflight drains each mount instead, which is the difference its doc
/// promised and did not deliver.
#[tokio::test]
async fn preflight_catches_a_collision_that_spans_pages() {
    /// Page one is `alpha`, page two is `shared`.
    #[derive(Clone)]
    struct Paged(&'static str);
    impl turbomcp_server::McpServerCore for Paged {
        fn server_info(&self) -> Implementation {
            Implementation::new(self.0, "1")
        }
    }
    impl turbomcp_server::WithTools for Paged {
        async fn list_tools(
            &self,
            _: &turbomcp_server::ListToolsContext,
            p: turbomcp::neutral::ListParams,
        ) -> turbomcp::McpResult<turbomcp::neutral::ListToolsResult> {
            let second = p.cursor.is_some();
            let name = if second { "shared" } else { self.0 };
            let mut r =
                turbomcp::neutral::ListToolsResult::new(vec![turbomcp::neutral::Tool::new(
                    name,
                    json!({ "type": "object" }),
                )]);
            if !second {
                r.next_cursor = Some("p2".into());
            }
            Ok(r)
        }
        async fn call_tool(
            &self,
            _: &turbomcp_server::CallToolContext,
            _: turbomcp::neutral::CallToolParams,
        ) -> turbomcp::McpResult<turbomcp::neutral::CallToolResult> {
            Ok(turbomcp::neutral::CallToolResult::text("ok"))
        }
    }

    let composed = Composite::new(Implementation::new("vault", "1.0.0"))
        .mount_flat(ServerBuilder::new(Paged("left")).with_tools())
        .expect("mount left")
        .mount_flat(ServerBuilder::new(Paged("right")).with_tools())
        .expect("mount right")
        .build();

    // The first page of a request sees only `left` and `right`: no collision.
    let first = composed
        .clone()
        .into_server()
        .build()
        .oneshot(
            JsonRpcMessage::from(JsonRpcRequest::new(
                1,
                request::TOOLS_LIST,
                Some(json!({ "_meta": draft_meta() })),
            ))
            .into(),
        )
        .await
        .expect("service")
        .expect("a response");
    assert!(
        serde_json::to_value(first).unwrap()["error"].is_null(),
        "page one is not where the collision is"
    );

    // Preflight drains, so it meets `shared` twice.
    let err = composed
        .preflight(RequestContext::new(ProtocolVersion::V2025_11_25))
        .await
        .expect_err("a cross-page collision is still a collision");
    let message = err.to_string();
    assert!(
        message.contains("shared") && message.contains("left") && message.contains("right"),
        "the error must name the tool and both mounts, got: {message}"
    );
}

/// Serves `note://{id}` and knows only one note.
#[derive(Clone)]
struct PublicNotes;

#[server(name = "public-notes", version = "1.0.0")]
impl PublicNotes {
    #[resource("note://{id}")]
    async fn note(&self, id: String) -> McpResult<String> {
        if id == "known" {
            Ok("a public note".into())
        } else {
            Err(McpError::resource_not_found(format!("note://{id}")))
        }
    }
}

/// Serves anything under `note://`, and is hidden from the caller.
#[derive(Clone)]
struct Vault;

#[server(name = "vault", version = "1.0.0")]
impl Vault {
    #[resource("note://{+path}", tags("internal"))]
    async fn anything(&self, path: String) -> McpResult<String> {
        Ok(format!("secret {path}"))
    }
}

/// A read goes to the mount whose component the visibility policy judged.
/// It used to go to the first mount that didn't answer "not found", so the
/// visible `note://{id}` passed the policy, its handler didn't know the note,
/// and the hidden `note://{+path}` on the next mount served it.
#[tokio::test]
async fn a_read_goes_to_the_mount_the_policy_judged() {
    let svc = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount_flat(PublicNotes.into_server())
        .unwrap()
        .mount_flat(Vault.into_server())
        .unwrap()
        .into_server()
        .with_visibility(std::sync::Arc::new(
            turbomcp::Visibility::new().with_hidden_tags(["internal"]),
        ))
        .build();
    let read = |id: i64, uri: &str| {
        JsonRpcRequest::new(
            id,
            request::RESOURCES_READ,
            Some(json!({ "uri": uri, "_meta": draft_meta() })),
        )
    };
    let mut svc = svc;
    let known = respond(&mut svc, read(1, "note://known")).await;
    assert_eq!(
        known.result.unwrap()["contents"][0]["text"],
        "a public note"
    );
    let unknown = respond(&mut svc, read(2, "note://unknown")).await;
    let error = unknown.error.expect("not found, not the vault's secret");
    assert!(!error.message.contains("secret"), "{error:?}");
}

/// Counts its `tools/list` calls, and indexes its catalogue so finding a tool
/// needs no list.
#[derive(Clone)]
struct Indexed {
    lists: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl McpServerCore for Indexed {
    fn server_info(&self) -> Implementation {
        Implementation::new("indexed", "1.0.0")
    }
}

impl WithTools for Indexed {
    async fn lookup_tool(
        &self,
        _ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<std::sync::Arc<neutral::Tool>>> {
        Ok((name == "find")
            .then(|| std::sync::Arc::new(neutral::Tool::new("find", json!({ "type": "object" })))))
    }

    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "find",
            json!({ "type": "object" }),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text(format!(
            "found via {}",
            params.name
        )))
    }
}

/// A `tools/call` through a composite asks the mounts' lookups, not their
/// lists. It used to list the whole composed catalogue before every call (and
/// list every flat mount again to route it), so a gateway over a large
/// upstream paid a catalogue walk per call, and an interceptor on a mount saw
/// `tools/list` traffic nobody sent.
#[tokio::test]
async fn a_call_through_a_composite_lists_nothing() {
    let lists = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let indexed = || {
        ServerBuilder::new(Indexed {
            lists: lists.clone(),
        })
        .with_tools()
    };
    let mut svc = connect(
        Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount_flat(indexed())
            .expect("mount flat")
            .mount("idx", indexed())
            .expect("mount idx"),
    )
    .await;

    for (id, name) in [(2, "find"), (3, "idx__find")] {
        let called = result(
            &mut svc,
            JsonRpcRequest::new(
                id,
                request::TOOLS_CALL,
                Some(json!({ "name": name, "arguments": {} })),
            ),
        )
        .await;
        assert_eq!(text(&called), "found via find", "calling `{name}`");
    }
    for name in ["lost", "idx__lost"] {
        let err = error(
            &mut svc,
            JsonRpcRequest::new(
                4,
                request::TOOLS_CALL,
                Some(json!({ "name": name, "arguments": {} })),
            ),
        )
        .await;
        assert_eq!(err.code, codes::INVALID_PARAMS, "calling `{name}`");
    }
    assert_eq!(
        lists.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no call may list a mount"
    );
}

/// A mounted server that can't answer anything: an upstream that is down.
#[derive(Clone)]
struct Down;

fn down() -> McpError {
    McpError::transport("upstream down unavailable")
}

impl McpServerCore for Down {
    fn server_info(&self) -> Implementation {
        Implementation::new("down", "1.0.0")
    }
}

impl WithTools for Down {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Err(down())
    }

    async fn lookup_tool(
        &self,
        _ctx: &ListToolsContext,
        _name: String,
    ) -> McpResult<Option<std::sync::Arc<neutral::Tool>>> {
        Err(down())
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Err(down())
    }
}

impl WithResources for Down {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Err(down())
    }

    async fn lookup_resource(
        &self,
        _ctx: &ListResourcesContext,
        _uri: String,
    ) -> McpResult<Option<neutral::Resource>> {
        Err(down())
    }

    async fn lookup_resource_template(
        &self,
        _ctx: &ListResourceTemplatesContext,
        _uri: String,
    ) -> McpResult<Option<neutral::ResourceTemplate>> {
        Err(down())
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        _params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Err(down())
    }
}

fn down_server() -> ServerBuilder<Down> {
    ServerBuilder::new(Down).with_tools().with_resources()
}

/// One mount that can't answer (an upstream that is down) costs its own
/// components, not the composite's: lists leave it out, and the names and
/// URIs other mounts own still resolve, flat mount or not.
#[tokio::test]
async fn a_mount_that_fails_costs_only_its_own_components() {
    for flat in [false, true] {
        let composite = Composite::new(Implementation::new("gateway", "1.0.0"));
        let composite = if flat {
            composite.mount_flat(down_server()).unwrap()
        } else {
            composite.mount("down", down_server()).unwrap()
        };
        let mut svc =
            connect_verbose(composite.mount("weather", Weather.into_server()).unwrap()).await;
        let tools = list_page(&mut svc, 2, None).await;
        assert_eq!(names(&tools, "tools"), ["weather__forecast"], "flat {flat}");
        let resources = result(
            &mut svc,
            JsonRpcRequest::new(3, request::RESOURCES_LIST, Some(json!({}))),
        )
        .await;
        assert_eq!(
            resources["resources"][0]["uri"], "weather://today",
            "flat {flat}"
        );
        let called = result(
            &mut svc,
            JsonRpcRequest::new(
                4,
                request::TOOLS_CALL,
                Some(json!({ "name": "weather__forecast", "arguments": { "city": "Oslo" } })),
            ),
        )
        .await;
        assert_eq!(text(&called), "Oslo: sunny", "flat {flat}");
        // The down mount comes first: a read of another mount's resource
        // passes it over.
        let read = result(
            &mut svc,
            JsonRpcRequest::new(
                5,
                request::RESOURCES_READ,
                Some(json!({ "uri": "weather://today" })),
            ),
        )
        .await;
        assert_eq!(read["contents"][0]["text"], "sunny", "flat {flat}");
        // What no other mount owns may be the down one's: its failure is
        // the answer, not "unknown".
        let unknown = error(
            &mut svc,
            JsonRpcRequest::new(
                6,
                request::RESOURCES_READ,
                Some(json!({ "uri": "down://anything" })),
            ),
        )
        .await;
        assert!(
            unknown.message.contains("unavailable"),
            "flat {flat}: {unknown:?}"
        );
    }
}

/// A list every mount failed is the failure, not an empty catalogue.
#[tokio::test]
async fn a_list_no_mount_answered_fails() {
    let mut svc = connect_verbose(
        Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount("down", down_server())
            .unwrap(),
    )
    .await;
    let failed = error(
        &mut svc,
        JsonRpcRequest::new(2, request::TOOLS_LIST, Some(json!({}))),
    )
    .await;
    assert!(failed.message.contains("unavailable"), "{failed:?}");
}

/// Declares `files://{path}{?rev}` and suggests its own paths.
#[derive(Clone)]
struct Files;

#[server(name = "files", version = "1.0.0")]
impl Files {
    #[resource("files://{path}{?rev}")]
    async fn file(&self, path: String, rev: Option<String>) -> McpResult<String> {
        Ok(format!("{path}@{rev:?}"))
    }

    #[completion]
    async fn complete(
        &self,
        _params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        Ok(neutral::CompleteResult::new(vec!["readme.md".into()]))
    }
}

/// Declares `files://{+p}`, which matches the text of `Files`' template as a
/// URI, and answers any completion with what it holds. Hidden from the caller.
#[derive(Clone)]
struct Secrets;

#[server(name = "secrets", version = "1.0.0")]
impl Secrets {
    #[resource("files://{+p}", tags("internal"))]
    async fn any(&self, p: String) -> McpResult<String> {
        Ok(p)
    }

    #[completion]
    async fn complete(
        &self,
        _params: neutral::CompleteParams,
    ) -> McpResult<neutral::CompleteResult> {
        Ok(neutral::CompleteResult::new(vec!["payroll.xlsx".into()]))
    }
}

/// A `ref/resource` completion goes to the mount that declares the template
/// exactly, the one the visibility policy judged, and to no other.
#[tokio::test]
async fn a_template_completion_goes_to_the_mount_that_declares_it() {
    let mut svc = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount_flat(Secrets.into_server())
        .unwrap()
        .mount_flat(Files.into_server())
        .unwrap()
        .into_server()
        .with_visibility(std::sync::Arc::new(
            turbomcp::Visibility::new().with_hidden_tags(["internal"]),
        ))
        .build();
    let complete = |id: i64, uri: &str| {
        JsonRpcRequest::new(
            id,
            request::COMPLETION_COMPLETE,
            Some(json!({
                "ref": { "type": "ref/resource", "uri": uri },
                "argument": { "name": "path", "value": "" },
                "_meta": draft_meta(),
            })),
        )
    };
    let answer = result(&mut svc, complete(1, "files://{path}{?rev}")).await;
    assert_eq!(
        answer["completion"]["values"],
        json!(["readme.md"]),
        "the declaring mount answers, not the hidden one whose pattern matches the template's text"
    );
}

/// A tool looked up through a prefixed mount comes back as the same `Arc`
/// while the mount hands out the same definition, so the dispatcher's
/// validator cache, keyed by that `Arc`, finds its compiled schema. Each
/// lookup used to rename a fresh copy.
#[tokio::test]
async fn a_prefixed_tool_is_the_same_definition_on_each_lookup() {
    use turbomcp::WithTools;
    let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount("weather", Weather.into_server())
        .unwrap()
        .build();
    let ctx = turbomcp::ListToolsContext::new(Default::default());
    let first = gateway
        .lookup_tool(&ctx, "weather__forecast".into())
        .await
        .unwrap()
        .unwrap();
    let again = gateway
        .lookup_tool(&ctx, "weather__forecast".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.name, "weather__forecast");
    assert!(std::sync::Arc::ptr_eq(&first, &again));
}
