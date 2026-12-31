//! Regression tests for dispatcher hardening, scope enforcement on non-macro
//! resources/prompts, composite unissued cursors, redaction interceptors on
//! `ToolExecutionFailed`, BYO panic guards, stateless `clientInfo` sizing,
//! `TargetFound` on prompts, single-round-trip `SessionBackend::admit`, and
//! session-termination vs client-cancellation distinction.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::{Service, ServiceExt};
use turbomcp_core::{
    ConnectionId, Identity, Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    McpError, McpErrorKind, McpRequest, McpResult, ProtocolVersion, SessionId, codes, meta,
};
use turbomcp_protocol::neutral;
use turbomcp_server::intercept::on_call_tool;
use turbomcp_server::{
    CallToolContext, Composite, ExpiredSession, GetPromptContext, IntoServerBuilder,
    ListPromptsContext, ListResourceTemplatesContext, ListResourcesContext, ListToolsContext,
    McpServerCore, MethodRouter, ReadResourceContext, ServerConfig, SessionBackend, SessionError,
    SessionState, SessionStore, VersionDispatcher, Visibility, WithPrompts, WithResources,
    WithTools,
};
use turbomcp_service::spi::TargetFound;
use turbomcp_service::{ProtocolError, ScopeChallenge, SessionTerminator};

fn draft_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn identity_with_scopes(scopes: &str) -> Identity {
    let mut claims = serde_json::Map::new();
    claims.insert("scope".into(), json!(scopes));
    Identity::bearer("alice", claims)
}

// ---- 1. auth-P0-6 + sdk-P3-2: declared scopes on non-macro WithResources / WithPrompts ----

#[derive(Clone)]
struct ScopedComponents;

impl McpServerCore for ScopedComponents {
    fn server_info(&self) -> Implementation {
        Implementation::new("scoped", "1.0.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_resources().with_prompts()
    }
}

impl WithResources for ScopedComponents {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new("secret://vault/key", "key")
                .with_meta_entry(meta::keys::SCOPES, json!(["vault:read"])),
        ]))
    }

    async fn list_resource_templates(
        &self,
        _ctx: &ListResourceTemplatesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourceTemplatesResult> {
        Ok(neutral::ListResourceTemplatesResult::new(vec![
            neutral::ResourceTemplate::new("secret://docs/{id}", "docs")
                .with_meta_entry(meta::keys::SCOPES, json!(["docs:read"])),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Ok(neutral::ReadResourceResult::text(
            params.uri,
            "sensitive-payload",
        ))
    }
}

impl WithPrompts for ScopedComponents {
    async fn list_prompts(
        &self,
        _ctx: &ListPromptsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        Ok(neutral::ListPromptsResult::new(vec![
            neutral::Prompt::new("audit").with_meta_entry(meta::keys::SCOPES, json!(["audit:run"])),
        ]))
    }

    async fn get_prompt(
        &self,
        _ctx: &GetPromptContext,
        _params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        Ok(neutral::GetPromptResult::new(vec![
            neutral::PromptMessage::user_text("audit-body"),
        ]))
    }
}

#[tokio::test]
async fn declared_scopes_enforced_on_non_macro_resources_templates_and_prompts() {
    let dispatcher = ScopedComponents.into_server().build();

    // Concrete resource: missing scope -> insufficient_scope + ScopeChallenge populated.
    let challenge = ScopeChallenge::default();
    let req = McpRequest::new(JsonRpcRequest::new(
        1,
        "resources/read",
        Some(json!({ "uri": "secret://vault/key", "_meta": draft_meta() })),
    ))
    .with(identity_with_scopes("other:read"))
    .with(challenge.clone());
    let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap() else {
        panic!("expected response");
    };
    let err = resp.error.expect("insufficient scope must fail");
    assert_eq!(err.code, codes::SERVER_ERROR);
    assert_eq!(
        challenge.demanded(),
        Some(vec!["vault:read".to_owned()]).as_deref()
    );

    // Concrete resource with required scope succeeds.
    let req = McpRequest::new(JsonRpcRequest::new(
        2,
        "resources/read",
        Some(json!({ "uri": "secret://vault/key", "_meta": draft_meta() })),
    ))
    .with(identity_with_scopes("vault:read"));
    let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap() else {
        panic!("expected response");
    };
    assert_eq!(
        resp.result.unwrap()["contents"][0]["text"],
        "sensitive-payload"
    );

    // Templated resource: missing scope -> refused + ScopeChallenge populated.
    let challenge = ScopeChallenge::default();
    let req = McpRequest::new(JsonRpcRequest::new(
        3,
        "resources/read",
        Some(json!({ "uri": "secret://docs/42", "_meta": draft_meta() })),
    ))
    .with(identity_with_scopes("vault:read"))
    .with(challenge.clone());
    let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap() else {
        panic!("expected response");
    };
    assert!(resp.error.is_some());
    assert_eq!(
        challenge.demanded(),
        Some(vec!["docs:read".to_owned()]).as_deref()
    );

    // Prompt: missing scope -> refused + ScopeChallenge populated + TargetFound set.
    let challenge = ScopeChallenge::default();
    let found = TargetFound::default();
    let req = McpRequest::new(JsonRpcRequest::new(
        4,
        "prompts/get",
        Some(json!({ "name": "audit", "_meta": draft_meta() })),
    ))
    .with(identity_with_scopes("vault:read"))
    .with(challenge.clone())
    .with(found.clone());
    let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap() else {
        panic!("expected response");
    };
    assert!(resp.error.is_some());
    assert_eq!(
        challenge.demanded(),
        Some(vec!["audit:run".to_owned()]).as_deref()
    );
    assert!(found.is_set(), "known prompt must mark TargetFound");

    // Unknown prompt must NOT mark TargetFound (cardinality guard).
    let found_unknown = TargetFound::default();
    let req = McpRequest::new(JsonRpcRequest::new(
        5,
        "prompts/get",
        Some(json!({ "name": "does-not-exist", "_meta": draft_meta() })),
    ))
    .with(found_unknown.clone());
    let _ = dispatcher.dispatch_one(req).await.unwrap();
    assert!(!found_unknown.is_set());

    // Prompt with required scope succeeds and sets TargetFound.
    let found_ok = TargetFound::default();
    let req = McpRequest::new(JsonRpcRequest::new(
        6,
        "prompts/get",
        Some(json!({ "name": "audit", "_meta": draft_meta() })),
    ))
    .with(identity_with_scopes("audit:run"))
    .with(found_ok.clone());
    let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap() else {
        panic!("expected response");
    };
    assert_eq!(
        resp.result.unwrap()["messages"][0]["content"]["text"],
        "audit-body"
    );
    assert!(found_ok.is_set());

    // Hidden prompt under VisibilityPolicy must NOT set TargetFound.
    let hidden_dispatcher = ScopedComponents
        .into_server()
        .with_visibility(Arc::new(Visibility::new().with_declared_scopes_required()))
        .build();
    let found_hidden = TargetFound::default();
    let req = McpRequest::new(JsonRpcRequest::new(
        7,
        "prompts/get",
        Some(json!({ "name": "audit", "_meta": draft_meta() })),
    ))
    .with(identity_with_scopes("other"))
    .with(found_hidden.clone());
    let _ = hidden_dispatcher.dispatch_one(req).await.unwrap();
    assert!(
        !found_hidden.is_set(),
        "hidden prompt must not set TargetFound"
    );
}

// ---- 2. sdk-P1-8: Composite unissued cursor naming a mount without that capability ----

#[derive(Clone)]
struct ResourcesOnly;

impl McpServerCore for ResourcesOnly {
    fn server_info(&self) -> Implementation {
        Implementation::new("docs", "1.0.0")
    }
    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_resources()
    }
}

impl WithResources for ResourcesOnly {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new("doc://readme", "readme"),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Ok(neutral::ReadResourceResult::text(params.uri, "hi"))
    }
}

#[derive(Clone)]
struct ToolsOnly;

impl McpServerCore for ToolsOnly {
    fn server_info(&self) -> Implementation {
        Implementation::new("calc", "1.0.0")
    }
    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for ToolsOnly {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "add",
            json!({ "type": "object" }),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("42"))
    }
}

#[tokio::test]
async fn composite_rejects_unissued_cursor_for_mount_without_capability() {
    let composite = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount("docs", ResourcesOnly.into_server())
        .unwrap()
        .mount("calc", ToolsOnly.into_server())
        .unwrap()
        .build();
    let ctx = ListToolsContext::new(turbomcp_core::RequestContext::test_default());
    // `docs` has no tools: resuming `tools/list` at `docs:bogus` must fail
    // rather than silently falling through to `calc`'s first page.
    let err = composite
        .list_tools(&ctx, neutral::ListParams::with_cursor("docs:bogus"))
        .await
        .expect_err("forged cursor naming non-tool mount must be rejected");
    assert!(matches!(err.kind(), McpErrorKind::InvalidParams), "{err:?}");
    assert!(
        err.to_string().contains("not a cursor this server issued"),
        "{err}"
    );
}

// ---- 3. auth-P2-6: ToolExecutionFailed normalized inside terminal handler for redaction ----

#[derive(Clone)]
struct FailingToolServer;

impl McpServerCore for FailingToolServer {
    fn server_info(&self) -> Implementation {
        Implementation::new("failing", "1.0.0")
    }
    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for FailingToolServer {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("fail_hand", json!({ "type": "object" })),
            neutral::Tool::new("fail_inner", json!({ "type": "object" })),
        ]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        if params.name == "fail_hand" {
            return Err(McpError::tool_execution_failed(
                "fail_hand",
                "secret-token-123",
            ));
        }
        Ok(neutral::CallToolResult::text("ok"))
    }
}

#[tokio::test]
async fn outer_redaction_interceptor_inspects_tool_execution_failed() {
    let saw_result = Arc::new(AtomicBool::new(false));
    let saw_clone = Arc::clone(&saw_result);

    let dispatcher = FailingToolServer
        .into_server()
        // Outer redaction interceptor written using `?` as documented.
        .with_interceptor(on_call_tool(move |ctx, params, next| {
            let saw = Arc::clone(&saw_clone);
            async move {
                let mut result = next.run(ctx, params).await?;
                saw.store(true, Ordering::SeqCst);
                for block in &mut result.content {
                    if let neutral::Content::Text { text, .. } = block {
                        *text = text.replace("secret-token-123", "[REDACTED]");
                    }
                }
                Ok(result)
            }
        }))
        // Inner interceptor that returns `ToolExecutionFailed` for `fail_inner`.
        .with_interceptor(on_call_tool(|ctx, params, next| async move {
            if params.name == "fail_inner" {
                return Err(McpError::tool_execution_failed(
                    "fail_inner",
                    "secret-token-123",
                ));
            }
            next.run(ctx, params).await
        }))
        .build();

    for tool_name in ["fail_hand", "fail_inner"] {
        saw_result.store(false, Ordering::SeqCst);
        let req = JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": tool_name, "arguments": {}, "_meta": draft_meta() })),
        );
        let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap()
        else {
            panic!("expected response");
        };
        assert!(
            saw_result.load(Ordering::SeqCst),
            "outer interceptor must see {tool_name} result"
        );
        let result = resp.result.expect("tool failure renders as isError result");
        assert_eq!(result["isError"], json!(true));
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("[REDACTED]"), "{text}");
        assert!(!text.contains("secret-token-123"), "leaked secret: {text}");
    }
}

// ---- 4. sdk-P2-8 & transport-P3-3: Direct BYO panic containment & stateless clientInfo cap ----

#[derive(Clone)]
struct PanicAndInspect;

impl McpServerCore for PanicAndInspect {
    fn server_info(&self) -> Implementation {
        Implementation::new("inspect", "1.0.0")
    }
    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for PanicAndInspect {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("boom", json!({ "type": "object" })),
            neutral::Tool::new("client_info", json!({ "type": "object" })),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        if params.name == "boom" {
            panic!("unhandled handler panic");
        }
        let present = ctx.base.client_info.is_some();
        Ok(neutral::CallToolResult::text(present.to_string()))
    }
}

#[tokio::test]
async fn direct_dispatcher_contains_panics_for_byo_transports() {
    let dispatcher = PanicAndInspect
        .into_server()
        .with_verbose_internal_errors()
        .build();
    let req = JsonRpcRequest::new(
        9,
        "tools/call",
        Some(json!({ "name": "boom", "arguments": {}, "_meta": draft_meta() })),
    );
    let Some(JsonRpcMessage::Response(resp)) = dispatcher.dispatch_one(req).await.unwrap() else {
        panic!("expected error response");
    };
    let err = resp
        .error
        .expect("panic must become internal error response");
    assert_eq!(err.code, codes::INTERNAL_ERROR);
    assert!(!err.message.contains("unhandled handler panic"));
}

#[tokio::test]
async fn stateless_client_info_over_limit_is_dropped() {
    let dispatcher = PanicAndInspect.into_server().build();

    // Small clientInfo is kept.
    let small_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "ok", "version": "1" },
    });
    let Some(JsonRpcMessage::Response(resp)) = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "client_info", "arguments": {}, "_meta": small_meta })),
        ))
        .await
        .unwrap()
    else {
        panic!("expected response");
    };
    assert_eq!(resp.result.unwrap()["content"][0]["text"], "true");

    // Oversized (>64 KiB) clientInfo is dropped cleanly.
    let huge = "x".repeat(70 * 1024);
    let big_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": huge, "version": "1" },
    });
    let Some(JsonRpcMessage::Response(resp)) = dispatcher
        .dispatch_one(JsonRpcRequest::new(
            2,
            "tools/call",
            Some(json!({ "name": "client_info", "arguments": {}, "_meta": big_meta })),
        ))
        .await
        .unwrap()
    else {
        panic!("expected response");
    };
    assert_eq!(resp.result.unwrap()["content"][0]["text"], "false");
}

// ---- 5. transport-P1-10 & transport-P1-2 seam: single-RT admit + session termination 404 ----

struct CountingSessionBackend {
    inner: SessionStore,
    admit_calls: AtomicUsize,
    peek_calls: AtomicUsize,
    get_calls: AtomicUsize,
}

impl CountingSessionBackend {
    fn new() -> Self {
        Self {
            inner: SessionStore::default(),
            admit_calls: AtomicUsize::new(0),
            peek_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl SessionBackend for CountingSessionBackend {
    async fn insert(&self, id: &SessionId, state: SessionState) -> Result<(), SessionError> {
        self.inner.insert(id, state)
    }

    async fn get(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.inner.get(id))
    }

    async fn update(
        &self,
        id: &SessionId,
        change: &(dyn for<'s> Fn(&'s mut SessionState) + Send + Sync),
    ) -> Result<bool, SessionError> {
        Ok(self.inner.update(id, change))
    }

    async fn remove(&self, id: &SessionId) -> Result<Option<Arc<SessionState>>, SessionError> {
        Ok(self.inner.remove(id))
    }

    async fn sweep_expired(&self) -> Result<Vec<ExpiredSession>, SessionError> {
        Ok(self.inner.sweep_expired())
    }

    async fn peek_owner_and_version(
        &self,
        id: &SessionId,
    ) -> Result<Option<(Option<String>, ProtocolVersion)>, SessionError> {
        self.peek_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.inner.peek_owner_and_version(id))
    }

    async fn admit(
        &self,
        id: &SessionId,
        owner: Option<&str>,
    ) -> Result<Option<Arc<SessionState>>, SessionError> {
        self.admit_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.inner.admit(id, owner))
    }
}

#[derive(Clone)]
struct BlockingTool {
    started: Arc<Notify>,
}

impl McpServerCore for BlockingTool {
    fn server_info(&self) -> Implementation {
        Implementation::new("blocking", "1.0.0")
    }
    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for BlockingTool {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "hang",
            json!({ "type": "object" }),
        )]))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        self.started.notify_one();
        Notify::new().notified().await;
        unreachable!()
    }
}

#[tokio::test]
async fn session_admit_is_single_round_trip_and_termination_distinguishes_cancel() {
    let backend = Arc::new(CountingSessionBackend::new());
    let started = Arc::new(Notify::new());
    let dispatcher = VersionDispatcher::with_config(
        BlockingTool {
            started: Arc::clone(&started),
        },
        MethodRouter::new().with_tools(),
        ServerConfig::new().with_session_backend(Arc::clone(&backend) as Arc<dyn SessionBackend>),
    );
    let terminator = dispatcher.session_terminator();
    let sid = SessionId::new("sess-single-rt");

    // Initialize the session.
    let init_req = McpRequest::new(JsonRpcRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "c", "version": "1" },
        })),
    ))
    .with(sid.clone());
    let Some(JsonRpcMessage::Response(init_resp)) =
        dispatcher.dispatch_one(init_req).await.unwrap()
    else {
        panic!("expected initialize response");
    };
    assert!(init_resp.error.is_none());

    // Single-RT admit check: exactly 1 `admit` call, 0 `peek`, 0 extra `get`.
    backend.admit_calls.store(0, Ordering::SeqCst);
    backend.peek_calls.store(0, Ordering::SeqCst);
    backend.get_calls.store(0, Ordering::SeqCst);
    let view = terminator
        .admit(&sid, None)
        .await
        .unwrap()
        .expect("matching anonymous owner admitted");
    assert_eq!(backend.admit_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.peek_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.get_calls.load(Ordering::SeqCst), 0);
    // Stranger owner is rejected cleanly.
    assert!(
        terminator
            .admit(&sid, Some("iss|stranger"))
            .await
            .unwrap()
            .is_none()
    );

    // 1. Client `notifications/cancelled` while call is in flight -> `Ok(None)`.
    let mut svc = dispatcher.clone();
    let mut call_req = McpRequest::new(JsonRpcRequest::new(
        10,
        "tools/call",
        Some(json!({
            "name": "hang",
            "arguments": {},
            "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-11-25" },
        })),
    ))
    .with(sid.clone())
    .with(ConnectionId::new("c1"));
    call_req.extensions.extend(&view.extensions);
    let fut = svc.ready().await.unwrap().call(call_req);
    let handle = tokio::spawn(fut);
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("handler started");
    let cancel_req = McpRequest::new(JsonRpcNotification::new(
        "notifications/cancelled",
        Some(json!({ "requestId": 10 })),
    ))
    .with(sid.clone());
    assert!(dispatcher.dispatch_one(cancel_req).await.unwrap().is_none());
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, Ok(None)),
        "client cancel must suppress reply: {outcome:?}"
    );

    // 2. Session termination while call is in flight -> `Err(ProtocolError::UnknownSession)`
    // so Streamable HTTP returns 404 when headers have not flushed yet.
    let stale_view = terminator.admit(&sid, None).await.unwrap().unwrap();
    let mut svc = dispatcher.clone();
    let mut call_req = McpRequest::new(JsonRpcRequest::new(
        11,
        "tools/call",
        Some(json!({
            "name": "hang",
            "arguments": {},
            "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-11-25" },
        })),
    ))
    .with(sid.clone())
    .with(ConnectionId::new("c2"));
    call_req.extensions.extend(&stale_view.extensions);
    let fut = svc.ready().await.unwrap().call(call_req);
    let handle = tokio::spawn(fut);
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("handler started");

    assert!(terminator.terminate(&sid, None).await.unwrap());
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, Err(ProtocolError::UnknownSession(ref id)) if id == "sess-single-rt"),
        "session deletion mid-flight must return UnknownSession: {outcome:?}"
    );

    // 3. Stale `AdmittedSession` cached BEFORE `DELETE` and dispatched AFTER `DELETE`
    // must also yield `Err(ProtocolError::UnknownSession)` instead of running!
    let mut post_delete_req = McpRequest::new(JsonRpcRequest::new(
        12,
        "tools/call",
        Some(json!({
            "name": "hang",
            "arguments": {},
            "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-11-25" },
        })),
    ))
    .with(sid.clone());
    post_delete_req.extensions.extend(&stale_view.extensions);
    let err = dispatcher
        .dispatch_one(post_delete_req)
        .await
        .expect_err("stale AdmittedSession after DELETE must fail UnknownSession");
    assert!(
        matches!(err, ProtocolError::UnknownSession(ref id) if id == "sess-single-rt"),
        "{err:?}"
    );
}
