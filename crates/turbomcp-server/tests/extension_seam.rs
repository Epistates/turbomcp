//! The extension seam across revisions (SEP-2133): an extension is advertised
//! and routed on the revisions it speaks, a session's `initialize`
//! declaration is what a stateful client opts in with, handlers can ask
//! whether the client declared one, and colliding registrations are refused
//! at build time.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tower::{Service, ServiceExt};
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, McpResult, ProtocolVersion,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, Extension, ExtensionRequest, LegacySessionAdapter, ListToolsContext,
    McpServerCore, MethodRouter, ServerConfigError, VersionDispatcher, WithTools,
};

const EVERYWHERE: &[ProtocolVersion] = &[
    ProtocolVersion::V2025_06_18,
    ProtocolVersion::V2025_11_25,
    ProtocolVersion::V2026_07_28,
];

/// An extension with one method, speaking the revisions it is given.
struct Echo {
    id: &'static str,
    methods: &'static [&'static str],
    versions: &'static [ProtocolVersion],
}

#[async_trait]
impl Extension for Echo {
    fn id(&self) -> &'static str {
        self.id
    }
    fn settings(&self) -> Value {
        json!({ "flavour": "echo" })
    }
    fn methods(&self) -> &'static [&'static str] {
        self.methods
    }
    fn protocol_versions(&self) -> &'static [ProtocolVersion] {
        self.versions
    }
    async fn dispatch(&self, request: ExtensionRequest) -> JsonRpcMessage {
        JsonRpcResponse::success(request.request.id, json!({ "echoed": self.id })).into()
    }
}

fn echo(id: &'static str, versions: &'static [ProtocolVersion]) -> Arc<Echo> {
    Arc::new(Echo {
        id,
        methods: &["echo/ping"],
        versions,
    })
}

/// A tool that reports whether the client declared `com.example/apps`.
#[derive(Clone)]
struct Probe;

impl McpServerCore for Probe {
    fn server_info(&self) -> Implementation {
        Implementation::new("probe", "1.0.0")
    }
}

impl WithTools for Probe {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "probe",
            json!({ "type": "object" }),
        )]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text(
            ctx.base.supports_extension("com.example/apps").to_string(),
        ))
    }
}

/// The two extensions every dispatcher here has.
fn config() -> turbomcp_server::ServerConfig {
    turbomcp_server::ServerConfig::new()
        .with_extension(echo("com.example/apps", EVERYWHERE))
        .with_extension(Arc::new(Echo {
            id: "com.example/modern",
            methods: &["modern/ping"],
            versions: &[ProtocolVersion::V2026_07_28],
        }))
}

fn dispatcher() -> VersionDispatcher<Probe> {
    VersionDispatcher::with_config(Probe, MethodRouter::new().with_tools(), config())
}

type Svc = LegacySessionAdapter<VersionDispatcher<Probe>>;

async fn reply(svc: &mut Svc, req: JsonRpcRequest) -> JsonRpcResponse {
    match svc.ready().await.unwrap().call(req.into()).await.unwrap() {
        Some(JsonRpcMessage::Response(r)) => r,
        other => panic!("expected a response, got {other:?}"),
    }
}

/// A session on `version`, declaring `extensions` in `initialize`. Returns
/// the service and the `initialize` result.
async fn session(version: &str, extensions: Value) -> (Svc, Value) {
    let mut svc = LegacySessionAdapter::new(dispatcher());
    let init = reply(
        &mut svc,
        JsonRpcRequest::new(
            0,
            "initialize",
            Some(json!({
                "protocolVersion": version,
                "capabilities": { "extensions": extensions },
                "clientInfo": { "name": "host", "version": "1" },
            })),
        ),
    )
    .await;
    (svc, init.result.expect("initialized"))
}

#[tokio::test]
async fn initialize_advertises_what_the_negotiated_revision_speaks() {
    for version in ["2025-11-25", "2025-06-18"] {
        let (_, init) = session(version, json!({})).await;
        let extensions = &init["capabilities"]["extensions"];
        assert_eq!(
            extensions["com.example/apps"],
            json!({ "flavour": "echo" }),
            "{version}: {init}"
        );
        assert!(
            extensions.get("com.example/modern").is_none(),
            "{version}: a 2026-07-28-only extension stays out: {init}"
        );
    }
}

#[tokio::test]
async fn discover_advertises_what_the_stateless_revision_speaks() {
    let mut svc = dispatcher();
    let out = svc
        .ready()
        .await
        .unwrap()
        .call(
            JsonRpcRequest::new(
                1,
                "server/discover",
                Some(json!({ "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                }})),
            )
            .into(),
        )
        .await
        .unwrap();
    let Some(JsonRpcMessage::Response(r)) = out else {
        panic!("expected a response");
    };
    let extensions = &r.result.unwrap()["capabilities"]["extensions"];
    assert!(extensions.get("com.example/apps").is_some());
    assert!(extensions.get("com.example/modern").is_some());
}

#[tokio::test]
async fn a_session_routes_an_extension_it_declared_in_initialize() {
    let (mut svc, _) = session("2025-11-25", json!({ "com.example/apps": {} })).await;
    let r = reply(&mut svc, JsonRpcRequest::new(1, "echo/ping", None)).await;
    assert_eq!(r.result.unwrap()["echoed"], "com.example/apps");

    // The handler sees the declaration too.
    let r = reply(
        &mut svc,
        JsonRpcRequest::new(2, "tools/call", Some(json!({ "name": "probe" }))),
    )
    .await;
    assert_eq!(r.result.unwrap()["content"][0]["text"], "true");
}

#[tokio::test]
async fn a_session_that_did_not_declare_it_is_told_what_to_declare() {
    let (mut svc, _) = session("2025-11-25", json!({})).await;
    let r = reply(&mut svc, JsonRpcRequest::new(1, "echo/ping", None)).await;
    let error = r.error.expect("refused");
    // Invalid Params: `-32021` exists only on the stateless wire.
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.unwrap()["requiredCapabilities"]["extensions"],
        json!({ "com.example/apps": {} })
    );
    let r = reply(
        &mut svc,
        JsonRpcRequest::new(2, "tools/call", Some(json!({ "name": "probe" }))),
    )
    .await;
    assert_eq!(r.result.unwrap()["content"][0]["text"], "false");
}

#[tokio::test]
async fn a_revision_the_extension_does_not_speak_does_not_route_to_it() {
    let (mut svc, _) = session("2025-11-25", json!({ "com.example/modern": {} })).await;
    let r = reply(&mut svc, JsonRpcRequest::new(1, "modern/ping", None)).await;
    assert_eq!(r.error.expect("unknown here").code, -32601);
}

#[test]
fn a_second_extension_with_the_same_id_is_refused() {
    let config = config().with_extension(echo("com.example/apps", EVERYWHERE));
    let error = VersionDispatcher::try_with_config(Probe, MethodRouter::new().with_tools(), config)
        .unwrap_err();
    assert!(
        matches!(error, ServerConfigError::DuplicateExtensionId { ref id } if id == "com.example/apps"),
        "{error}"
    );
}

#[test]
fn an_extension_claiming_a_core_method_is_refused() {
    let config = turbomcp_server::ServerConfig::new().with_extension(Arc::new(Echo {
        id: "com.example/hijack",
        methods: &["tools/call"],
        versions: EVERYWHERE,
    }));
    let error = VersionDispatcher::try_with_config(Probe, MethodRouter::new().with_tools(), config)
        .unwrap_err();
    assert!(
        matches!(
            error,
            ServerConfigError::CoreMethodCollision { ref method, .. } if method == "tools/call"
        ),
        "{error}"
    );
}

#[test]
fn two_extensions_claiming_one_method_on_one_revision_are_refused() {
    let config =
        config().with_extension(echo("com.example/other", &[ProtocolVersion::V2025_11_25]));
    let error = VersionDispatcher::try_with_config(Probe, MethodRouter::new().with_tools(), config)
        .unwrap_err();
    assert!(
        matches!(
            error,
            ServerConfigError::ExtensionMethodCollision { ref method, .. } if method == "echo/ping"
        ),
        "{error}"
    );
}

#[test]
#[should_panic(expected = "registered twice")]
fn the_panicking_build_wrapper_keeps_reporting_invalid_extensions() {
    let _ = VersionDispatcher::with_config(
        Probe,
        MethodRouter::new(),
        config().with_extension(echo("com.example/apps", EVERYWHERE)),
    );
}

/// The Tasks extension's shape: `tasks/get` is core on `2025-11-25`, so an
/// extension may claim it only on the revision where it isn't.
#[test]
fn a_method_core_on_another_revision_may_be_claimed_where_it_is_not() {
    let _ = VersionDispatcher::with_config(
        Probe,
        MethodRouter::new(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(Echo {
            id: "com.example/tasks",
            methods: &["tasks/get"],
            versions: &[ProtocolVersion::V2026_07_28],
        })),
    );
}

/// An extension that does not require client declaration (Skills / Events /
/// Apps pattern) and gates app-only tool calls and `ui://` resource reads.
struct OpenAndGatedExt {
    called: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl Extension for OpenAndGatedExt {
    fn id(&self) -> &'static str {
        "com.example/ui-open"
    }

    fn methods(&self) -> &'static [&'static str] {
        &["open/ping"]
    }

    fn contributes_resources(&self) -> bool {
        true
    }

    fn requires_client_declaration(&self) -> bool {
        false
    }

    fn protocol_versions(&self) -> &'static [ProtocolVersion] {
        EVERYWHERE
    }

    async fn dispatch(&self, request: ExtensionRequest) -> JsonRpcMessage {
        JsonRpcResponse::success(request.request.id, json!({ "open": true })).into()
    }

    async fn read_resource(
        &self,
        uri: &str,
        context: &turbomcp_core::RequestContext,
    ) -> Option<McpResult<neutral::ReadResourceResult>> {
        if uri.starts_with("skill://") {
            return Some(Ok(neutral::ReadResourceResult::text(uri, "skill-content")));
        }
        if uri.starts_with("ui://") {
            if !context.supports_extension(self.id()) {
                return Some(Err(turbomcp_core::McpError::invalid_params(
                    "ui:// resources require client extension declaration",
                )));
            }
            return Some(Ok(neutral::ReadResourceResult::text(uri, "<html></html>")));
        }
        None
    }

    fn authorize_tool_call(
        &self,
        tool: &neutral::Tool,
        context: &turbomcp_core::RequestContext,
    ) -> McpResult<()> {
        if tool.name == "probe" && !context.supports_extension(self.id()) {
            return Err(turbomcp_core::McpError::invalid_params(format!(
                "unknown tool: {}",
                tool.name
            )));
        }
        self.called.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn optional_declaration_extension_serves_methods_resources_and_authorizes_tools() {
    let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dispatcher = VersionDispatcher::with_config(
        Probe,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(OpenAndGatedExt {
            called: Arc::clone(&called),
        })),
    );
    let mut svc = LegacySessionAdapter::new(dispatcher);
    // Initialize WITHOUT declaring `com.example/ui-open`.
    let _ = reply(
        &mut svc,
        JsonRpcRequest::new(
            0,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "plain", "version": "1" },
            })),
        ),
    )
    .await;

    // 1. Custom method succeeds even without client declaration.
    let open = reply(&mut svc, JsonRpcRequest::new(1, "open/ping", None)).await;
    assert_eq!(open.result.expect("open method")["open"], json!(true));

    // 2. `skill://` resource is served to non-declaring client.
    let skill = reply(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "resources/read",
            Some(json!({ "uri": "skill://demo/SKILL.md" })),
        ),
    )
    .await;
    assert_eq!(
        skill.result.expect("skill resource")["contents"][0]["text"],
        "skill-content"
    );

    // 3. `ui://` resource is intercepted and blocked by the extension even when
    // the client did NOT declare the extension (never falling through to core).
    let blocked_ui = reply(
        &mut svc,
        JsonRpcRequest::new(3, "resources/read", Some(json!({ "uri": "ui://panel" }))),
    )
    .await;
    assert_eq!(
        blocked_ui.error.expect("ui:// refused").code,
        turbomcp_core::codes::INVALID_PARAMS
    );

    // 4. `authorize_tool_call` refuses app-only tool before handler runs.
    let blocked_tool = reply(
        &mut svc,
        JsonRpcRequest::new(4, "tools/call", Some(json!({ "name": "probe" }))),
    )
    .await;
    assert_eq!(
        blocked_tool.error.expect("tool refused").code,
        turbomcp_core::codes::INVALID_PARAMS
    );
    assert!(!called.load(std::sync::atomic::Ordering::SeqCst));

    // 5. A client that DOES declare the extension passes both `ui://` and `authorize_tool_call`.
    let declaring = VersionDispatcher::with_config(
        Probe,
        MethodRouter::new().with_tools(),
        turbomcp_server::ServerConfig::new().with_extension(Arc::new(OpenAndGatedExt {
            called: Arc::clone(&called),
        })),
    );
    let draft_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": { "com.example/ui-open": {} }
        }
    });
    let Some(JsonRpcMessage::Response(ui_ok)) = declaring
        .dispatch_one(JsonRpcRequest::new(
            5,
            "resources/read",
            Some(json!({ "uri": "ui://panel", "_meta": draft_meta.clone() })),
        ))
        .await
        .unwrap()
    else {
        panic!("expected response");
    };
    assert_eq!(
        ui_ok.result.unwrap()["contents"][0]["text"],
        "<html></html>"
    );

    let Some(JsonRpcMessage::Response(tool_ok)) = declaring
        .dispatch_one(JsonRpcRequest::new(
            6,
            "tools/call",
            Some(json!({ "name": "probe", "_meta": draft_meta })),
        ))
        .await
        .unwrap()
    else {
        panic!("expected response");
    };
    assert!(tool_ok.error.is_none());
    assert!(called.load(std::sync::atomic::Ordering::SeqCst));
}
