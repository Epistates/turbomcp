//! Deep bidirectional cross-SDK protocol flows between `turbomcp` and `rmcp`
//! 3.17.1 (both directions: `turbomcp` client <-> `rmcp` server and `rmcp`
//! client <-> `turbomcp` server):
//!
//! 1. Streamable HTTP SSE response mode (`json_response = false`), standalone
//!    `GET` notification stream, and session `DELETE` / `404` recovery.
//! 2. `2026-07-28` SEP-2322 MRTR (`input_required` elicitation, sampling,
//!    roots, and integrity-sealed `requestState` echo across multiple rounds).
//! 3. `2026-07-28` `subscriptions/listen` + acknowledgment + `list_changed`
//!    delivery.
//! 4. `2026-07-28` SEP-2663 Tasks (`tasks/get`, `tasks/update`, `tasks/cancel`).
//! 5. `2026-07-28` SEP-2640 Skills (`skills/list`, `skills/get`,
//!    `resources/read`, `resources/directory/read`, plus digest/frontmatter
//!    verification).
//! 6. `2026-07-28` SEP-2243 `x-mcp-header` / `Mcp-Param-*` custom header
//!    mirroring & Base64 encoding for non-ASCII parameter values.
//! 7. `2025-11-25` cancellation (`notifications/cancelled`) and progress
//!    notifications (`notifications/progress`).

#![allow(
    deprecated,
    reason = "exercises 2025-11-25 and MRTR sampling/roots flows"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rmcp::handler::client::progress::ProgressDispatcher;
use rmcp::model::{
    self as rm, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    CancelledNotificationParam, ClientCapabilities, ClientConfig, ClientRequest, ContentBlock,
    CreateMessageRequest, CreateMessageRequestParams, CreateMessageResult, CreateTaskResult,
    ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability,
    FormElicitationCapability, GetSkillRequestParams, GetSkillResult, GetTaskParams, GetTaskResult,
    Implementation, InputRequest, InputRequests, InputRequiredResult, InputResponses,
    ListRootsRequest, ListRootsResult, ListSkillsResult, NumberOrString, PaginatedRequestParams,
    ProgressNotificationParam, ProtocolVersion, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Request, RequestStateCodec, Resource, ResourceContents, Role, Root,
    SamplingCapability, SamplingMessage, SamplingMessageContentBlock, ServerCapabilities,
    ServerConfig, ServerNotification, Skill, SkillFrontmatter, SkillResource, SkillResources,
    SubscriptionFilter, TaskPayload, TaskStatus as RmcpTaskStatus, Tool, UpdateTaskParams,
};
use rmcp::service::{
    ClientLifecycleMode, ClientServiceExt, NotificationContext, PeerRequestOptions, RequestContext,
    RoleClient, RoleServer, SubscriptionContext, SubscriptionSink,
};
use rmcp::task_manager::{TaskExit, TaskManager, TaskOptions};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ClientHandler, ErrorData as RmcpError, ServerHandler, ServiceExt, object};
use serde_json::{Map, Value, json};
use tokio::io::{BufReader, split};
use tokio::sync::{Mutex, Notify};
use turbomcp::client::{
    CallOptions, ClientBuilder, ClientResult, ConnectMode, Detached, ElicitationHandler,
    HandlerContext, NotificationHandler, RootsHandler, SamplingHandler, SubscriptionEvent,
    TaskStatus, connect_http, reqwest,
};
use turbomcp::ext_tasks::TasksExtension;
use turbomcp::http::{Http, HttpConfig};
use turbomcp::prelude::*;
use turbomcp::skills::{
    Skill as TurboSkill, SkillCatalog, SkillsExtension, declare as declare_skills, get_skill,
    list_skills, read_skill_directory, read_skill_file, verify_file, verify_frontmatter,
};
use turbomcp::{LegacySessionAdapter, SerdeJsonCodec, Server, serve};
use turbomcp_service::io::LineTransport;

const WAIT: Duration = Duration::from_secs(5);
const REQUEST_STATE_KEY: &[u8] = b"turbomcp-interop-rmcp-flows-key!";

fn rmcp_text(result: &CallToolResult) -> String {
    let v = serde_json::to_value(result).expect("serialize rmcp CallToolResult");
    v["content"][0]["text"]
        .as_str()
        .expect("text content")
        .to_owned()
}

async fn drain<E: std::fmt::Debug>(server: tokio::task::JoinHandle<Result<(), E>>) {
    tokio::time::timeout(WAIT, server)
        .await
        .expect("server drain timeout")
        .expect("server task failed")
        .expect("server shutdown failed");
}

async fn wait_for_progress(seen: &Mutex<Vec<f64>>, notify: &Notify, expected: usize) -> Vec<f64> {
    tokio::time::timeout(WAIT, async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = seen.lock().await;
                if guard.len() >= expected {
                    return guard.clone();
                }
            }
            notified.await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {expected} rmcp progress notifications"))
}

// ============================================================================
// Shared skill fixtures (used by both rmcp and turbomcp servers)
// ============================================================================

const DEMO_SKILL_MD: &[u8] = b"---\nname: demo-skill\ndescription: Cross-SDK demo skill\nlicense: MIT\n---\n\n# Demo skill\n";
const DEMO_GUIDE_MD: &[u8] = b"# Guide\n\nFollow the cross-SDK verification checklist.\n";
const LIVE_SKILL_MD: &[u8] =
    b"---\nname: live-skill\ndescription: Dynamically generated skill\n---\n\n# Live skill\n";

fn build_turbo_skills() -> SkillsExtension {
    let demo_uri = "skill://demo-skill/SKILL.md";
    let guide_uri = "skill://demo-skill/docs/guide.md";
    let live_uri = "skill://live-skill/SKILL.md";

    let demo = TurboSkill::from_skill_md(demo_uri, DEMO_SKILL_MD).expect("demo SKILL.md");
    let live_fm = TurboSkill::from_skill_md(live_uri, LIVE_SKILL_MD)
        .expect("live SKILL.md")
        .frontmatter;
    let live = TurboSkill::dynamic(live_uri, live_fm);

    let catalog = SkillCatalog::builder()
        .file(demo_uri, DEMO_SKILL_MD)
        .file(guide_uri, DEMO_GUIDE_MD)
        .file(live_uri, LIVE_SKILL_MD)
        .skill(demo)
        .skill(live)
        .build()
        .expect("valid skills catalog");
    SkillsExtension::new(catalog)
        .with_directory_read(true)
        .with_list_resources(true)
}

// ============================================================================
// Shared TurboMCP rich server & client handlers
// ============================================================================

#[derive(Clone, Default)]
struct TurboFlowState {
    cancel_entered: Arc<Notify>,
    cancel_observed: Arc<AtomicBool>,
    cancel_done: Arc<Notify>,
}

#[derive(Clone)]
struct TurboFlowServer {
    state: TurboFlowState,
}

#[server(name = "turbo-flow-server", version = "1.0.0")]
impl TurboFlowServer {
    /// Add two integers.
    #[tool(description = "Add two integers")]
    async fn add(&self, a: i64, b: i64) -> McpResult<String> {
        Ok((a + b).to_string())
    }

    /// Emit 3 progress updates, then finish.
    #[tool(description = "Emit progress notifications then finish")]
    async fn progress_job(&self, ctx: &CallToolContext) -> McpResult<String> {
        ctx.progress.report(1.0, Some(3.0), Some("step-1")).await;
        ctx.progress.report(2.0, Some(3.0), Some("step-2")).await;
        ctx.progress.report(3.0, Some(3.0), Some("step-3")).await;
        Ok("progressed".to_owned())
    }

    /// Wait until cancelled by the client.
    #[tool(description = "Wait until cancelled")]
    async fn slow_cancel(&self, ctx: &CallToolContext) -> McpResult<String> {
        self.state.cancel_entered.notify_one();
        tokio::select! {
            () = ctx.base.cancellation.cancelled() => {
                self.state.cancel_observed.store(true, Ordering::SeqCst);
                self.state.cancel_done.notify_one();
                Err(McpError::internal("cancelled"))
            }
            () = tokio::time::sleep(Duration::from_secs(10)) => {
                Ok("timed-out".to_owned())
            }
        }
    }

    /// SEP-2322 MRTR flow exercising elicitation, sampling, roots, and signed
    /// `requestState` across rounds.
    #[tool(description = "MRTR multi-input and requestState flow")]
    async fn mrtr_flow(&self, ctx: &CallToolContext) -> McpResult<String> {
        ctx.client.store_state(&json!({ "stage": "mrtr-v1" }))?;
        let elicit = ctx
            .client
            .elicit(
                "user_name",
                neutral::ElicitParams::new(
                    "Enter user name",
                    json!({
                        "type": "object",
                        "properties": { "name": { "type": "string" } },
                        "required": ["name"],
                    }),
                ),
            )
            .await;
        let sample = ctx
            .client
            .create_message(
                "greeting",
                neutral::CreateMessageParams::new(
                    vec![neutral::SamplingMessage::text(
                        neutral::Role::User,
                        "Say hi",
                    )],
                    32,
                ),
            )
            .await;
        let roots = ctx.client.list_roots("client_roots").await;
        let (elicit, sample, roots) = (elicit?, sample?, roots?);

        let loaded: Option<Value> = ctx.client.load_state()?;
        let stage = loaded
            .as_ref()
            .and_then(|v| v.get("stage"))
            .and_then(Value::as_str)
            .unwrap_or("missing");
        let name = elicit
            .content
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let sampled = sample
            .content
            .iter()
            .find_map(|b| match b {
                neutral::SamplingContent::Media(neutral::Content::Text { text, .. }) => Some(text),
                _ => None,
            })
            .map_or("none", String::as_str);
        Ok(format!(
            "stage={stage};name={name};sampled={sampled};roots={}",
            roots.roots.len()
        ))
    }

    /// SEP-2243 custom parameter header mirrored to `Mcp-Param-region`.
    #[tool(description = "Echo a mirrored parameter header")]
    async fn deploy(
        &self,
        #[description("Target region")]
        #[mcp_header]
        region: String,
    ) -> McpResult<String> {
        Ok(format!("deployed:{region}"))
    }

    /// SEP-2663 task that completes asynchronously.
    #[tool(task, description = "Compute result inside an async task")]
    async fn compute_task(&self, value: i64) -> McpResult<String> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(format!("task-result={value}"))
    }

    /// SEP-2663 task that parks on in-task elicitation (`tasks/update`).
    #[tool(task, description = "Park on confirmation input inside a task")]
    async fn confirm_task(&self, ctx: &CallToolContext) -> McpResult<String> {
        let outcome = ctx
            .client
            .elicit(
                "confirm",
                neutral::ElicitParams::new(
                    "Confirm action?",
                    json!({
                        "type": "object",
                        "properties": { "ok": { "type": "boolean" } },
                        "required": ["ok"],
                    }),
                ),
            )
            .await?;
        let ok = outcome
            .content
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(format!("confirmed={ok}"))
    }

    /// SEP-2663 task that waits for `tasks/cancel`.
    #[tool(task, description = "Slow cancellable task")]
    async fn slow_task(&self, ctx: &CallToolContext) -> McpResult<String> {
        tokio::select! {
            () = ctx.base.cancellation.cancelled() => Err(McpError::internal("task cancelled")),
            () = tokio::time::sleep(Duration::from_secs(10)) => Ok("finished".to_owned()),
        }
    }
}

#[derive(Clone, Default)]
struct TurboAutoHandler {
    tools_changed: Arc<Notify>,
}

#[turbomcp::async_trait]
impl ElicitationHandler for TurboAutoHandler {
    async fn elicit(
        &self,
        _ctx: &HandlerContext,
        request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        let mut content = Map::new();
        if let Some(props) = request
            .requested_schema
            .get("properties")
            .and_then(Value::as_object)
        {
            for (k, v) in props {
                let val = match v.get("type").and_then(Value::as_str) {
                    Some("boolean") => Value::Bool(true),
                    Some("integer" | "number") => Value::from(1),
                    _ => Value::String("TurboUser".to_owned()),
                };
                content.insert(k.clone(), val);
            }
        }
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            content,
        ))
    }
}

#[turbomcp::async_trait]
impl SamplingHandler for TurboAutoHandler {
    async fn create_message(
        &self,
        _ctx: &HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult> {
        Ok(neutral::CreateMessageResult::text(
            "turbo-model",
            "hello-from-turbo-sampler",
        ))
    }
}

#[turbomcp::async_trait]
impl RootsHandler for TurboAutoHandler {
    async fn list_roots(&self, _ctx: &HandlerContext) -> ClientResult<neutral::ListRootsResult> {
        let root = neutral::Root::new("file:///workspace/turbo").expect("valid file URI");
        Ok(neutral::ListRootsResult::new(vec![root]))
    }
}

#[turbomcp::async_trait]
impl NotificationHandler for TurboAutoHandler {
    async fn on_tools_list_changed(&self) {
        self.tools_changed.notify_one();
    }
}

// ============================================================================
// Shared rmcp rich server & client handlers
// ============================================================================

#[derive(Clone)]
struct RmcpFlowServer {
    protocol_version: ProtocolVersion,
    request_state: RequestStateCodec,
    tasks: TaskManager,
    subscriptions: Arc<Mutex<Vec<SubscriptionSink>>>,
    subscribed: Arc<Notify>,
    listen_cancelled: Arc<Notify>,
    legacy_peers: Arc<Mutex<Vec<rmcp::Peer<RoleServer>>>>,
    cancel_entered: Arc<Notify>,
    cancel_observed: Arc<AtomicBool>,
    cancel_done: Arc<Notify>,
}

impl RmcpFlowServer {
    fn new(protocol_version: ProtocolVersion) -> Self {
        Self {
            protocol_version,
            request_state: RequestStateCodec::new_unchecked(REQUEST_STATE_KEY),
            tasks: TaskManager::new(),
            subscriptions: Arc::new(Mutex::new(Vec::new())),
            subscribed: Arc::new(Notify::new()),
            listen_cancelled: Arc::new(Notify::new()),
            legacy_peers: Arc::new(Mutex::new(Vec::new())),
            cancel_entered: Arc::new(Notify::new()),
            cancel_observed: Arc::new(AtomicBool::new(false)),
            cancel_done: Arc::new(Notify::new()),
        }
    }

    fn deploy_tool() -> Tool {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": { "type": "string", "x-mcp-header": "Region" }
            },
            "required": ["region"]
        });
        Tool::new(
            "deploy",
            "Deploy with SEP-2243 mirrored Region header",
            Arc::new(schema.as_object().expect("object").clone()),
        )
    }

    fn skill_entries() -> Vec<Skill> {
        vec![
            Skill::new(
                "skill://demo-skill/SKILL.md",
                SkillFrontmatter::new("demo-skill", "Cross-SDK demo skill")
                    .with_field("license", "MIT"),
                SkillResources::Files(vec![
                    SkillResource::from_bytes("skill://demo-skill/SKILL.md", DEMO_SKILL_MD),
                    SkillResource::from_bytes("skill://demo-skill/docs/guide.md", DEMO_GUIDE_MD),
                ]),
            ),
            Skill::new(
                "skill://live-skill/SKILL.md",
                SkillFrontmatter::new("live-skill", "Dynamically generated skill"),
                SkillResources::Dynamic,
            ),
        ]
    }
}

impl ServerHandler for RmcpFlowServer {
    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        std::borrow::Cow::Owned(vec![self.protocol_version.clone()])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        (name == "deploy").then(Self::deploy_tool)
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_tasks()
                .enable_skills_with_directory_read()
                .build(),
        )
        .with_server_info(Implementation::new("rmcp-flow-server", "1.0.0"))
        .with_protocol_version(self.protocol_version.clone())
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        self.legacy_peers.lock().await.push(context.peer.clone());
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<rm::ListToolsResult, RmcpError> {
        let obj = |v: Value| Arc::new(v.as_object().expect("object").clone());
        Ok(rm::ListToolsResult::with_all_items(vec![
            Tool::new(
                "add",
                "Add two integers",
                obj(json!({
                    "type": "object",
                    "properties": { "a": { "type": "integer" }, "b": { "type": "integer" } },
                    "required": ["a", "b"]
                })),
            ),
            Self::deploy_tool(),
            Tool::new(
                "mrtr_flow",
                "Two-round MRTR with elicitation, sampling, roots, and requestState",
                obj(json!({ "type": "object", "properties": {} })),
            ),
            Tool::new(
                "compute_task",
                "Async task returning a computed value",
                obj(json!({
                    "type": "object",
                    "properties": { "value": { "type": "integer" } },
                    "required": ["value"]
                })),
            ),
            Tool::new(
                "confirm_task",
                "Async task requesting elicitation via tasks/update",
                obj(json!({ "type": "object", "properties": {} })),
            ),
            Tool::new(
                "slow_task",
                "Async cancellable task",
                obj(json!({ "type": "object", "properties": {} })),
            ),
            Tool::new(
                "progress_job",
                "Emit progress updates",
                obj(json!({ "type": "object", "properties": {} })),
            ),
            Tool::new(
                "slow_cancel",
                "Block until cancelled",
                obj(json!({ "type": "object", "properties": {} })),
            ),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, RmcpError> {
        let args = request.arguments.clone().unwrap_or_default();
        match request.name.as_ref() {
            "add" => {
                let a = args.get("a").and_then(Value::as_i64).unwrap_or(0);
                let b = args.get("b").and_then(Value::as_i64).unwrap_or(0);
                Ok(CallToolResult::success(vec![ContentBlock::text((a + b).to_string())]).into())
            }
            "deploy" => {
                let region = args
                    .get("region")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                Ok(
                    CallToolResult::success(vec![ContentBlock::text(format!("deployed:{region}"))])
                        .into(),
                )
            }
            "mrtr_flow" => {
                let stage = match request.request_state.as_deref() {
                    None => 0,
                    Some(sealed) => {
                        let decoded: Value = self
                            .request_state
                            .open_json(sealed)
                            .map_err(|_| RmcpError::invalid_params("bad requestState", None))?;
                        decoded.get("stage").and_then(Value::as_u64).unwrap_or(0)
                    }
                };
                match stage {
                    0 => {
                        let sealed = self
                            .request_state
                            .seal_json(&json!({ "stage": 1 }))
                            .map_err(|e| RmcpError::internal_error(e.to_string(), None))?;
                        let mut reqs = InputRequests::new();
                        reqs.insert(
                            "user_name".into(),
                            InputRequest::Elicitation(ElicitRequest::new(
                                ElicitRequestParams::FormElicitationParams {
                                    meta: None,
                                    message: "Your name?".into(),
                                    requested_schema: serde_json::from_value(json!({
                                        "type": "object",
                                        "properties": { "name": { "type": "string" } },
                                        "required": ["name"]
                                    }))
                                    .unwrap(),
                                },
                            )),
                        );
                        reqs.insert(
                            "greeting".into(),
                            InputRequest::CreateMessage(CreateMessageRequest::new(
                                CreateMessageRequestParams::new(
                                    vec![SamplingMessage::user_text("Say hi")],
                                    32,
                                ),
                            )),
                        );
                        reqs.insert(
                            "client_roots".into(),
                            InputRequest::ListRoots(ListRootsRequest::default()),
                        );
                        Ok(InputRequiredResult::new(Some(reqs), Some(sealed)).into())
                    }
                    1 => {
                        let responses = request
                            .input_responses
                            .as_ref()
                            .ok_or_else(|| RmcpError::invalid_params("missing responses", None))?;
                        let name = responses["user_name"]["content"]["name"]
                            .as_str()
                            .unwrap_or("missing");
                        let roots_len = responses["client_roots"]["roots"]
                            .as_array()
                            .map_or(0, Vec::len);
                        let sealed = self
                            .request_state
                            .seal_json(&json!({ "stage": 2, "name": name, "roots": roots_len }))
                            .map_err(|e| RmcpError::internal_error(e.to_string(), None))?;
                        let mut reqs = InputRequests::new();
                        reqs.insert(
                            "confirm".into(),
                            InputRequest::Elicitation(ElicitRequest::new(
                                ElicitRequestParams::FormElicitationParams {
                                    meta: None,
                                    message: "Confirm?".into(),
                                    requested_schema: serde_json::from_value(json!({
                                        "type": "object",
                                        "properties": { "ok": { "type": "boolean" } },
                                        "required": ["ok"]
                                    }))
                                    .unwrap(),
                                },
                            )),
                        );
                        Ok(InputRequiredResult::new(Some(reqs), Some(sealed)).into())
                    }
                    _ => {
                        let state: Value = self
                            .request_state
                            .open_json(request.request_state.as_deref().unwrap_or_default())
                            .map_err(|_| RmcpError::invalid_params("bad state", None))?;
                        let name = state["name"].as_str().unwrap_or("?");
                        let roots = state["roots"].as_u64().unwrap_or(0);
                        let ok = request
                            .input_responses
                            .as_ref()
                            .and_then(|r| r.get("confirm"))
                            .and_then(|c| c["content"]["ok"].as_bool())
                            .unwrap_or(false);
                        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                            "state-ok;name={name};roots={roots};ok={ok}"
                        ))])
                        .into())
                    }
                }
            }
            "compute_task" => {
                let value = args.get("value").and_then(Value::as_i64).unwrap_or(0);
                let task =
                    self.tasks
                        .spawn(TaskOptions::new().with_poll_interval_ms(10), move |_ctx| {
                            Box::pin(async move {
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                                    "task-result={value}"
                                ))]))
                            })
                        });
                Ok(CreateTaskResult::new(task).into())
            }
            "confirm_task" => {
                let task =
                    self.tasks
                        .spawn(TaskOptions::new().with_poll_interval_ms(10), move |ctx| {
                            Box::pin(async move {
                                ctx.set_status_message("awaiting confirmation");
                                let response = ctx
                                    .request_input(
                                        "confirm",
                                        InputRequest::Elicitation(ElicitRequest::new(
                                            ElicitRequestParams::FormElicitationParams {
                                                meta: None,
                                                message: "Confirm action?".into(),
                                                requested_schema: serde_json::from_value(json!({
                                                    "type": "object",
                                                    "properties": { "ok": { "type": "boolean" } },
                                                    "required": ["ok"]
                                                }))
                                                .unwrap(),
                                            },
                                        )),
                                    )
                                    .await?;
                                let ok = response["content"]["ok"].as_bool().unwrap_or(false);
                                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                                    "confirmed={ok}"
                                ))]))
                            })
                        });
                Ok(CreateTaskResult::new(task).into())
            }
            "slow_task" => {
                let task = self
                    .tasks
                    .spawn(TaskOptions::new().with_poll_interval_ms(10), move |ctx| {
                        Box::pin(async move {
                            tokio::select! {
                                () = ctx.cancelled() => Err(TaskExit::Cancelled),
                                () = tokio::time::sleep(Duration::from_secs(10)) => {
                                    Ok(CallToolResult::success(vec![ContentBlock::text("finished")]))
                                }
                            }
                        })
                    });
                Ok(CreateTaskResult::new(task).into())
            }
            "progress_job" => {
                if let Some(token) = context.meta.get_progress_token() {
                    for step in 1..=3 {
                        let _ = context
                            .peer
                            .notify_progress(
                                ProgressNotificationParam::new(token.clone(), f64::from(step))
                                    .with_total(3.0)
                                    .with_message(format!("step-{step}")),
                            )
                            .await;
                    }
                }
                Ok(CallToolResult::success(vec![ContentBlock::text("progressed")]).into())
            }
            "slow_cancel" => {
                self.cancel_entered.notify_one();
                tokio::select! {
                    () = context.ct.cancelled() => {
                        self.cancel_observed.store(true, Ordering::SeqCst);
                        self.cancel_done.notify_one();
                        Err(RmcpError::internal_error("cancelled", None))
                    }
                    () = tokio::time::sleep(Duration::from_secs(10)) => {
                        Ok(CallToolResult::success(vec![ContentBlock::text("timed-out")]).into())
                    }
                }
            }
            other => Err(RmcpError::invalid_params(
                format!("unknown tool: {other}"),
                None,
            )),
        }
    }

    async fn on_cancelled(
        &self,
        _notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        self.cancel_observed.store(true, Ordering::SeqCst);
        self.cancel_done.notify_one();
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.supported_by(&self.get_info().capabilities))
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), RmcpError> {
        self.subscriptions.lock().await.push(context.sink().clone());
        self.subscribed.notify_one();
        context.cancelled().await;
        self.listen_cancelled.notify_one();
        Ok(())
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, RmcpError> {
        Ok(GetTaskResult::new(self.tasks.get_task(&request.task_id)?))
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), RmcpError> {
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), RmcpError> {
        self.tasks.cancel_task(&request.task_id)
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, RmcpError> {
        Ok(ListSkillsResult::with_all_items(Self::skill_entries()))
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, RmcpError> {
        let skill = Self::skill_entries()
            .into_iter()
            .find(|s| s.uri == request.uri)
            .ok_or_else(|| RmcpError::invalid_params("unknown skill", None))?;
        Ok(GetSkillResult::new(skill))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, RmcpError> {
        let text = match request.uri.as_str() {
            "skill://demo-skill/SKILL.md" => std::str::from_utf8(DEMO_SKILL_MD).unwrap(),
            "skill://demo-skill/docs/guide.md" => std::str::from_utf8(DEMO_GUIDE_MD).unwrap(),
            "skill://live-skill/SKILL.md" => std::str::from_utf8(LIVE_SKILL_MD).unwrap(),
            other => {
                return Err(RmcpError::resource_not_found(
                    format!("not found: {other}"),
                    None,
                ));
            }
        };
        Ok(
            ReadResourceResult::new(vec![ResourceContents::TextResourceContents {
                uri: request.uri,
                mime_type: Some("text/markdown".into()),
                text: text.to_owned(),
                meta: None,
            }])
            .into(),
        )
    }

    async fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceDirectoryResult, RmcpError> {
        match request.uri.as_str() {
            "skill://demo-skill" => Ok(ReadResourceDirectoryResult::with_all_items(vec![
                Resource::new("skill://demo-skill/SKILL.md", "SKILL.md")
                    .with_mime_type("text/markdown"),
                Resource::new("skill://demo-skill/docs", "docs")
                    .with_mime_type(rm::DIRECTORY_MIME_TYPE),
            ])),
            "skill://demo-skill/docs" => Ok(ReadResourceDirectoryResult::with_all_items(vec![
                Resource::new("skill://demo-skill/docs/guide.md", "guide.md")
                    .with_mime_type("text/markdown"),
            ])),
            other => Err(RmcpError::invalid_params(
                format!("not a directory: {other}"),
                None,
            )),
        }
    }
}

#[derive(Clone, Default)]
struct RmcpFlowClient {
    tools_changed: Arc<Notify>,
    progress: ProgressDispatcher,
    progress_seen: Arc<Mutex<Vec<f64>>>,
    progress_notify: Arc<Notify>,
    enable_tasks: bool,
}

impl ClientHandler for RmcpFlowClient {
    fn get_info(&self) -> ClientConfig {
        let mut caps = ClientCapabilities::builder()
            .enable_elicitation()
            .enable_sampling()
            .enable_roots();
        if self.enable_tasks {
            caps = caps.enable_tasks();
        }
        let mut config = ClientConfig::new(
            caps.build(),
            Implementation::new("rmcp-flow-client", "1.0.0"),
        );
        config.capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new().with_schema_validation(true)),
        );
        config.capabilities.sampling = Some(SamplingCapability::default());
        config
    }

    async fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, RmcpError> {
        Ok(ElicitResult::new(ElicitationAction::Accept)
            .with_content(json!({ "name": "RmcpUser", "ok": true })))
    }

    async fn create_message(
        &self,
        _params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, RmcpError> {
        Ok(CreateMessageResult::new(
            SamplingMessage::new(
                Role::Assistant,
                SamplingMessageContentBlock::text("hello-from-rmcp-sampler"),
            ),
            "rmcp-model".into(),
        ))
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, RmcpError> {
        Ok(ListRootsResult::new(vec![Root::new(
            "file:///workspace/rmcp",
        )]))
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.tools_changed.notify_one();
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress_seen.lock().await.push(params.progress);
        self.progress_notify.notify_waiters();
        self.progress.handle_notification(params).await;
    }
}

// ============================================================================
// 1. Streamable HTTP SSE mode + standalone GET + session DELETE / 404 recovery
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_http_sse_standalone_get_and_404_recovery_with_rmcp_server() {
    use rmcp::transport::streamable_http_server::session::SessionManager;

    let server_handler = RmcpFlowServer::new(ProtocolVersion::V_2025_11_25);
    let peers = Arc::clone(&server_handler.legacy_peers);
    let sessions = Arc::new(LocalSessionManager::default());
    let sessions_for_service = Arc::clone(&sessions);
    let service = StreamableHttpService::new(
        move || Ok(server_handler.clone()),
        sessions_for_service,
        StreamableHttpServerConfig::default()
            .with_json_response(false)
            .with_legacy_session_mode(true)
            .with_sse_keep_alive(None),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let app = axum::Router::new().nest_service("/mcp", service);
        let _ = axum::serve(listener, app).await;
    });

    let notify_handler = TurboAutoHandler::default();
    let tools_changed = Arc::clone(&notify_handler.tools_changed);
    let client = connect_http(
        ClientBuilder::new("turbomcp-sse-interop", "1.0.0")
            .with_connect_mode(ConnectMode::Stateful)
            .with_notifications(notify_handler),
        format!("http://{addr}/mcp"),
    )
    .await
    .expect("connect over HTTP SSE");
    assert_eq!(client.protocol_version().as_str(), "2025-11-25");

    // 1) POST answered via `text/event-stream` (`json_response = false`).
    let mut args = Map::new();
    args.insert("a".into(), json!(19));
    args.insert("b".into(), json!(23));
    let sum = client
        .call_tool("add")
        .arguments(args)
        .await
        .expect("SSE tool call");
    assert_eq!(sum.text_content().as_deref(), Some("42"));

    // 2) Standalone GET SSE stream carries server-initiated `tools/list_changed`.
    // Allow standalone GET stream to attach on the rmcp session.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let peer = {
        let guard = peers.lock().await;
        guard.first().cloned().expect("rmcp captured peer")
    };
    peer.notify_tool_list_changed()
        .await
        .expect("rmcp notify_tool_list_changed");
    tokio::time::timeout(WAIT, tools_changed.notified())
        .await
        .expect("turbomcp client received tools/list_changed on standalone GET SSE");

    // 3) Server-side session expiry triggers HTTP 404; turbomcp transparently
    // re-handshakes and succeeds on the next request.
    let active_ids: Vec<Arc<str>> = sessions.sessions.read().await.keys().cloned().collect();
    assert!(!active_ids.is_empty(), "rmcp session should be registered");
    for sid in active_ids {
        sessions
            .close_session(&sid)
            .await
            .expect("close rmcp session");
    }

    let mut args2 = Map::new();
    args2.insert("a".into(), json!(3));
    args2.insert("b".into(), json!(4));
    let recovered = client
        .call_tool("add")
        .arguments(args2)
        .await
        .expect("turbomcp recovered from HTTP 404 session loss");
    assert_eq!(recovered.text_content().as_deref(), Some("7"));

    // 4) Stateless 2026-07-28 SSE (`json_response = false`).
    client.close().await;
    server.abort();

    let stateless_handler = RmcpFlowServer::new(ProtocolVersion::V_2026_07_28);
    let stateless_service = StreamableHttpService::new(
        move || Ok(stateless_handler.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_json_response(false)
            .with_legacy_session_mode(false)
            .with_sse_keep_alive(None),
    );
    let listener2 = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr2 = listener2.local_addr().expect("addr");
    let server2 = tokio::spawn(async move {
        let app = axum::Router::new().nest_service("/mcp", stateless_service);
        let _ = axum::serve(listener2, app).await;
    });
    let stateless_client = connect_http(
        ClientBuilder::new("turbomcp-sse-stateless", "1.0.0")
            .with_connect_mode(ConnectMode::Stateless),
        format!("http://{addr2}/mcp"),
    )
    .await
    .expect("stateless HTTP SSE connect");
    let mut args3 = Map::new();
    args3.insert("a".into(), json!(5));
    args3.insert("b".into(), json!(6));
    let res = stateless_client
        .call_tool("add")
        .arguments(args3)
        .await
        .expect("stateless SSE tool call");
    assert_eq!(res.text_content().as_deref(), Some("11"));
    stateless_client.close().await;
    server2.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_http_sse_standalone_get_and_delete_with_turbomcp_server() {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = turbomcp::CancellationToken::new();
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    let server = Server::new(
        TurboFlowServer {
            state: TurboFlowState::default(),
        }
        .into_server()
        .build(),
    );
    let notifier = server.notifier();
    let handle = tokio::spawn(server.serve(Http::listener(listener).with_config(config)));
    let url = format!("http://{addr}/mcp");

    // 1) Stateful 2025-11-25 HTTP: POST upgraded to SSE (progress tool) + standalone GET.
    let handler = RmcpFlowClient::default();
    let tools_changed = Arc::clone(&handler.tools_changed);
    let progress_seen = Arc::clone(&handler.progress_seen);
    let progress_notify = Arc::clone(&handler.progress_notify);
    let client = handler
        .serve(StreamableHttpClientTransport::from_uri(url.clone()))
        .await
        .expect("rmcp HTTP connect (2025-11-25)");

    let req_handle = client
        .send_cancellable_request(
            ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new(
                "progress_job",
            ))),
            PeerRequestOptions::no_options(),
        )
        .await
        .expect("send progress_job");
    let resp = req_handle
        .await_response()
        .await
        .expect("progress_job reply");
    let rm::ServerResult::CallToolResult(call_result) = resp else {
        panic!("expected CallToolResult, got {resp:?}");
    };
    assert_eq!(rmcp_text(&call_result), "progressed");
    // rmcp spawns notification callbacks concurrently across tasks; wait until
    // all three progress steps have been recorded.
    let mut got_progress = wait_for_progress(&progress_seen, &progress_notify, 3).await;
    got_progress.sort_by(f64::total_cmp);
    assert_eq!(got_progress, vec![1.0, 2.0, 3.0]);

    // Emit server-initiated `tools/list_changed` delivered over standalone GET SSE.
    tokio::time::sleep(Duration::from_millis(80)).await;
    notifier.tools_list_changed();
    tokio::time::timeout(WAIT, tools_changed.notified())
        .await
        .expect("rmcp received tools/list_changed on standalone GET SSE");

    // Closing rmcp sends HTTP DELETE terminating the session cleanly.
    client.cancel().await.expect("rmcp HTTP close");

    // Verify raw session DELETE -> 204 and post-DELETE reuse -> 404 on TurboMCP.
    let raw_http = reqwest::Client::new();
    let init_resp = raw_http
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "delete-probe", "version": "1.0.0" }
            }
        }))
        .send()
        .await
        .expect("init");
    assert_eq!(init_resp.status(), 200);
    let sid = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("Mcp-Session-Id")
        .to_owned();
    let del_resp = raw_http
        .delete(&url)
        .header("mcp-session-id", &sid)
        .send()
        .await
        .expect("DELETE session");
    assert_eq!(del_resp.status(), 204);
    let after_del = raw_http
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &sid)
        .header("mcp-protocol-version", "2025-11-25")
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }))
        .send()
        .await
        .expect("post after DELETE");
    assert_eq!(after_del.status(), 404);

    shutdown.cancel();
    drain(handle).await;
}

// ============================================================================
// 2. 2026-07-28 MRTR (elicitation + sampling + roots + requestState echo)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_mrtr_with_rmcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let server = tokio::spawn(async move {
        let running = RmcpFlowServer::new(ProtocolVersion::V_2026_07_28)
            .serve((s_rd, s_wr))
            .await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let handler = TurboAutoHandler::default();
    let client = ClientBuilder::new("turbomcp-mrtr", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .with_elicitation(handler.clone())
        .with_sampling(handler.clone())
        .with_roots(handler)
        .connect(transport)
        .await
        .expect("connect");

    let result = client
        .call_tool("mrtr_flow")
        .arguments(Map::new())
        .await
        .expect("multi-round MRTR completes");
    assert_eq!(
        result.text_content().as_deref(),
        Some("state-ok;name=TurboUser;roots=1;ok=true")
    );

    drop(client);
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_mrtr_with_turbomcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let service = LegacySessionAdapter::new(
        TurboFlowServer {
            state: TurboFlowState::default(),
        }
        .into_server()
        .build(),
    );
    let server = tokio::spawn(serve(transport, service));

    let client = RmcpFlowClient::default()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("rmcp discover");

    let result = client
        .call_tool(CallToolRequestParams::new("mrtr_flow"))
        .await
        .expect("rmcp MRTR completes against turbomcp");
    assert_eq!(
        rmcp_text(&result),
        "stage=mrtr-v1;name=RmcpUser;sampled=hello-from-rmcp-sampler;roots=1"
    );

    client.cancel().await.expect("rmcp close");
    drain(server).await;
}

// ============================================================================
// 3. 2026-07-28 subscriptions/listen + acknowledgment + list_changed delivery
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_subscriptions_listen_with_rmcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let rmcp_server = RmcpFlowServer::new(ProtocolVersion::V_2026_07_28);
    let subs = Arc::clone(&rmcp_server.subscriptions);
    let subscribed = Arc::clone(&rmcp_server.subscribed);
    let listen_cancelled = Arc::clone(&rmcp_server.listen_cancelled);
    let server = tokio::spawn(async move {
        let running = rmcp_server.serve((s_rd, s_wr)).await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = ClientBuilder::new("turbomcp-sub", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .connect(transport)
        .await
        .expect("connect");

    let mut filter = neutral::SubscriptionFilter::new();
    filter.tools_list_changed = true;
    let mut sub = client
        .listen(filter)
        .await
        .expect("subscriptions/listen acknowledged");
    assert!(sub.accepted().tools_list_changed);

    tokio::time::timeout(WAIT, subscribed.notified())
        .await
        .expect("rmcp recorded subscription");
    let sink = subs.lock().await.first().cloned().expect("sink");
    sink.notify_tool_list_changed()
        .await
        .expect("emit tools/list_changed");

    let event = tokio::time::timeout(WAIT, sub.next())
        .await
        .expect("receive event timeout");
    assert_eq!(event, Some(SubscriptionEvent::ToolsListChanged));

    drop(sink);
    subs.lock().await.clear();
    sub.cancel();
    tokio::time::timeout(WAIT, listen_cancelled.notified())
        .await
        .expect("rmcp listen handler cancelled cleanly");
    client.close().await;
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_subscriptions_listen_with_turbomcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let dispatcher = TurboFlowServer {
        state: TurboFlowState::default(),
    }
    .into_server()
    .build();
    let notifier = dispatcher.notifier();
    let server = tokio::spawn(serve(transport, LegacySessionAdapter::new(dispatcher)));

    let client = RmcpFlowClient::default()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("rmcp discover");

    let mut filter = SubscriptionFilter::default();
    filter.tools_list_changed = Some(true);
    let mut sub = client
        .peer()
        .listen(filter)
        .await
        .expect("rmcp listen acknowledged");
    assert_eq!(sub.acknowledged().tools_list_changed, Some(true));

    notifier.tools_list_changed();
    let notification = tokio::time::timeout(WAIT, sub.next())
        .await
        .expect("notification timeout")
        .expect("subscription stream ok");
    assert!(
        matches!(
            notification,
            Some(ServerNotification::ToolListChangedNotification(_))
        ),
        "expected ToolListChangedNotification, got {notification:?}"
    );

    sub.cancel().await.expect("cancel subscription");
    client.cancel().await.expect("rmcp close");
    drain(server).await;
}

// ============================================================================
// 4. 2026-07-28 SEP-2663 Tasks (tasks/get, tasks/update, tasks/cancel)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_tasks_with_rmcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let server = tokio::spawn(async move {
        let running = RmcpFlowServer::new(ProtocolVersion::V_2026_07_28)
            .serve((s_rd, s_wr))
            .await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let handler = TurboAutoHandler::default();
    let client = ClientBuilder::new("turbomcp-tasks", "1.0.0")
        .with_connect_mode(ConnectMode::Stateless)
        .with_tasks()
        .with_elicitation(handler)
        .connect(transport)
        .await
        .expect("connect");

    // 1) tasks/get + completion
    let mut args = Map::new();
    args.insert("value".into(), json!(42));
    let Detached::Task(task) = client
        .call_tool_detached("compute_task", args, &CallOptions::default())
        .await
        .expect("detached compute_task")
    else {
        panic!("expected Detached::Task");
    };
    let info = task.get().await.expect("tasks/get");
    assert_eq!(info.task_id, task.id());
    let done = task.wait().await.expect("wait compute_task");
    assert_eq!(done.text_content().as_deref(), Some("task-result=42"));

    // 2) tasks/update (in-task elicitation)
    let Detached::Task(input_task) = client
        .call_tool_detached("confirm_task", Map::new(), &CallOptions::default())
        .await
        .expect("detached confirm_task")
    else {
        panic!("expected Detached::Task for confirm_task");
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let state = input_task.get().await.expect("poll confirm_task");
        if state.status == TaskStatus::InputRequired {
            assert!(state.input_requests.contains_key("confirm"));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "confirm_task never reached InputRequired (last: {:?})",
            state.status
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let mut responses = Map::new();
    responses.insert(
        "confirm".into(),
        json!({ "action": "accept", "content": { "ok": true } }),
    );
    client
        .task_update(input_task.id(), responses)
        .await
        .expect("tasks/update");
    let confirmed = input_task.wait().await.expect("wait confirm_task");
    assert_eq!(confirmed.text_content().as_deref(), Some("confirmed=true"));

    // 3) tasks/cancel
    let Detached::Task(slow) = client
        .call_tool_detached("slow_task", Map::new(), &CallOptions::default())
        .await
        .expect("detached slow_task")
    else {
        panic!("expected Detached::Task for slow_task");
    };
    slow.cancel().await.expect("tasks/cancel");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let state = slow.get().await.expect("poll slow_task");
        if state.status == TaskStatus::Cancelled {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow_task never reached Cancelled (last: {:?})",
            state.status
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    drop(task);
    drop(input_task);
    drop(slow);
    client.close().await;
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_tasks_with_turbomcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let dispatcher = TurboFlowServer {
        state: TurboFlowState::default(),
    }
    .into_server()
    .with_extension(Arc::new(TasksExtension::new()))
    .build();
    let server = tokio::spawn(serve(transport, LegacySessionAdapter::new(dispatcher)));

    let client = RmcpFlowClient {
        enable_tasks: true,
        ..RmcpFlowClient::default()
    }
    .serve_with_lifecycle(
        client_io,
        ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
    )
    .await
    .expect("rmcp discover");

    // 1) tasks/get + completion
    let CallToolResponse::Task(create) = client
        .peer()
        .call_tool_once(
            CallToolRequestParams::new("compute_task").with_arguments(object!({ "value": 99 })),
        )
        .await
        .expect("call compute_task")
    else {
        panic!("expected CreateTaskResult");
    };
    let task_id = create.task.task_id.clone();
    let deadline = tokio::time::Instant::now() + WAIT;
    let completed = loop {
        let info = client
            .peer()
            .get_task(GetTaskParams::new(task_id.clone()))
            .await
            .expect("tasks/get");
        if info.task.status().is_terminal() {
            break info.task;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "compute_task timeout"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    match completed.payload {
        TaskPayload::Completed { result } => {
            let res: CallToolResult = serde_json::from_value(Value::Object(result)).unwrap();
            assert_eq!(rmcp_text(&res), "task-result=99");
        }
        other => panic!("expected Completed payload, got {other:?}"),
    }

    // 2) tasks/update (in-task elicitation)
    let CallToolResponse::Task(create_confirm) = client
        .peer()
        .call_tool_once(CallToolRequestParams::new("confirm_task"))
        .await
        .expect("call confirm_task")
    else {
        panic!("expected CreateTaskResult for confirm_task");
    };
    let confirm_id = create_confirm.task.task_id.clone();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let info = client
            .peer()
            .get_task(GetTaskParams::new(confirm_id.clone()))
            .await
            .expect("get confirm_task");
        if info.task.status() == RmcpTaskStatus::InputRequired {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "confirm_task never parked for input (last: {:?})",
            info.task.status()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let mut responses = InputResponses::new();
    responses.insert(
        "confirm".into(),
        json!({ "action": "accept", "content": { "ok": true } }),
    );
    client
        .peer()
        .update_task(UpdateTaskParams::new(confirm_id.clone(), responses))
        .await
        .expect("tasks/update");
    let deadline = tokio::time::Instant::now() + WAIT;
    let done_confirm = loop {
        let info = client
            .peer()
            .get_task(GetTaskParams::new(confirm_id.clone()))
            .await
            .expect("get confirm_task after update");
        if info.task.status().is_terminal() {
            break info.task;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "confirm_task completion timeout"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    match done_confirm.payload {
        TaskPayload::Completed { result } => {
            let res: CallToolResult = serde_json::from_value(Value::Object(result)).unwrap();
            assert_eq!(rmcp_text(&res), "confirmed=true");
        }
        other => panic!("expected Completed payload, got {other:?}"),
    }

    // 3) tasks/cancel
    let CallToolResponse::Task(create_slow) = client
        .peer()
        .call_tool_once(CallToolRequestParams::new("slow_task"))
        .await
        .expect("call slow_task")
    else {
        panic!("expected CreateTaskResult for slow_task");
    };
    let slow_id = create_slow.task.task_id.clone();
    client
        .peer()
        .cancel_task(CancelTaskParams::new(slow_id.clone()))
        .await
        .expect("tasks/cancel");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let info = client
            .peer()
            .get_task(GetTaskParams::new(slow_id.clone()))
            .await
            .expect("get slow_task");
        if info.task.status() == RmcpTaskStatus::Cancelled {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow_task never cancelled (last: {:?})",
            info.task.status()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    client.cancel().await.expect("rmcp close");
    drain(server).await;
}

// ============================================================================
// 5. 2026-07-28 SEP-2640 Skills (skills/list, skills/get, resources/read,
//    resources/directory/read)
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_skills_with_rmcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let server = tokio::spawn(async move {
        let running = RmcpFlowServer::new(ProtocolVersion::V_2026_07_28)
            .serve((s_rd, s_wr))
            .await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = declare_skills(
        ClientBuilder::new("turbomcp-skills", "1.0.0").with_connect_mode(ConnectMode::Stateless),
        true,
    )
    .connect(transport)
    .await
    .expect("connect");

    let listed = list_skills(&client, None).await.expect("skills/list");
    assert_eq!(listed.skills.len(), 2);

    let got = get_skill(&client, "skill://demo-skill/SKILL.md")
        .await
        .expect("skills/get");
    assert_eq!(got.skill.name(), Some("demo-skill"));
    assert_eq!(
        got.skill.frontmatter.get("license").and_then(Value::as_str),
        Some("MIT")
    );

    let md = read_skill_file(&client, "skill://demo-skill/SKILL.md")
        .await
        .expect("read SKILL.md");
    let md_bytes = match &md.contents[0] {
        neutral::ResourceContents::Text { text, .. } => text.as_bytes(),
        neutral::ResourceContents::Blob { .. } => panic!("expected text SKILL.md"),
        _ => panic!("unexpected ResourceContents variant"),
    };
    verify_frontmatter(&got.skill, md_bytes).expect("frontmatter matches");
    verify_file(&got.skill, "skill://demo-skill/SKILL.md", md_bytes).expect("digest matches");

    let guide = read_skill_file(&client, "skill://demo-skill/docs/guide.md")
        .await
        .expect("read guide.md");
    let guide_bytes = match &guide.contents[0] {
        neutral::ResourceContents::Text { text, .. } => text.as_bytes(),
        _ => panic!("expected text guide.md"),
    };
    verify_file(&got.skill, "skill://demo-skill/docs/guide.md", guide_bytes)
        .expect("guide digest matches");

    let dir = read_skill_directory(&client, "skill://demo-skill", None)
        .await
        .expect("resources/directory/read");
    assert!(
        dir.resources
            .iter()
            .any(|r| r.uri == "skill://demo-skill/docs"
                && r.mime_type.as_deref() == Some(turbomcp::skills::DIRECTORY_MIME_TYPE))
    );

    drop(client);
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_skills_with_turbomcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let dispatcher = TurboFlowServer {
        state: TurboFlowState::default(),
    }
    .into_server()
    .with_extension(Arc::new(build_turbo_skills()))
    .build();
    let server = tokio::spawn(serve(transport, LegacySessionAdapter::new(dispatcher)));

    let client = RmcpFlowClient::default()
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("rmcp discover");

    let listed = client.peer().list_skills(None).await.expect("skills/list");
    assert_eq!(listed.skills.len(), 2);

    let got = client
        .peer()
        .get_skill(GetSkillRequestParams::new("skill://demo-skill/SKILL.md"))
        .await
        .expect("skills/get");
    assert_eq!(got.skill.frontmatter.name, "demo-skill");
    assert!(matches!(got.skill.resources, SkillResources::Files(ref f) if f.len() == 2));

    let read = client
        .peer()
        .read_resource(ReadResourceRequestParams::new(
            "skill://demo-skill/docs/guide.md",
        ))
        .await
        .expect("read guide.md");
    let read_json = serde_json::to_value(&read).unwrap();
    assert_eq!(
        read_json["contents"][0]["text"].as_str(),
        Some(std::str::from_utf8(DEMO_GUIDE_MD).unwrap())
    );

    let dir = client
        .peer()
        .read_resource_directory(ReadResourceDirectoryRequestParams::new(
            "skill://demo-skill",
        ))
        .await
        .expect("resources/directory/read");
    assert!(
        dir.resources
            .iter()
            .any(|r| r.uri == "skill://demo-skill/docs"
                && r.mime_type.as_deref() == Some(rm::DIRECTORY_MIME_TYPE))
    );

    client.cancel().await.expect("rmcp close");
    drain(server).await;
}

// ============================================================================
// 6. 2026-07-28 SEP-2243 x-mcp-header / Mcp-Param-* mirroring & Base64
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_http_client_sep2243_headers_with_rmcp_http_server() {
    let handler = RmcpFlowServer::new(ProtocolVersion::V_2026_07_28);
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_json_response(true)
            .with_legacy_session_mode(false)
            .with_sse_keep_alive(None),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let app = axum::Router::new().nest_service("/mcp", service);
        let _ = axum::serve(listener, app).await;
    });

    let client = connect_http(
        ClientBuilder::new("turbomcp-sep2243", "1.0.0").with_connect_mode(ConnectMode::Stateless),
        format!("http://{addr}/mcp"),
    )
    .await
    .expect("connect");

    // Listing teaches the client the `x-mcp-header: Region` mirror.
    let tools = client.list_all_tools().await.expect("list_tools");
    assert!(tools.iter().any(|t| t.name == "deploy"));

    // Plain ASCII token-safe value.
    let mut ascii_args = Map::new();
    ascii_args.insert("region".into(), json!("us-west1"));
    let ascii = client
        .call_tool("deploy")
        .arguments(ascii_args)
        .await
        .expect("ASCII Mcp-Param-Region call");
    assert_eq!(ascii.text_content().as_deref(), Some("deployed:us-west1"));

    // Non-ASCII UTF-8 value requiring Base64 encoding (`=?UTF-8?B?...?=` or `:base64:`).
    let mut utf8_args = Map::new();
    utf8_args.insert("region".into(), json!("héllo wörld"));
    let utf8 = client
        .call_tool("deploy")
        .arguments(utf8_args)
        .await
        .expect("Base64 Mcp-Param-Region call");
    assert_eq!(utf8.text_content().as_deref(), Some("deployed:héllo wörld"));

    client.close().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_http_client_sep2243_headers_with_turbomcp_http_server() {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = turbomcp::CancellationToken::new();
    let config = HttpConfig::new().with_shutdown(shutdown.clone());
    let server = tokio::spawn(
        TurboFlowServer {
            state: TurboFlowState::default(),
        }
        .into_server()
        .serve(Http::listener(listener).with_config(config)),
    );
    let url = format!("http://{addr}/mcp");

    let client = RmcpFlowClient::default()
        .serve_with_lifecycle(
            StreamableHttpClientTransport::from_uri(url),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("rmcp discover");

    // Listing teaches rmcp's HTTP client the `x-mcp-header` mirror on `deploy`.
    let tools = client.list_all_tools().await.expect("list_all_tools");
    assert!(tools.iter().any(|t| t.name == "deploy"));

    // Plain ASCII token-safe value.
    let ascii = client
        .call_tool(
            CallToolRequestParams::new("deploy")
                .with_arguments(object!({ "region": "eu-central1" })),
        )
        .await
        .expect("rmcp ASCII mirrored header call");
    assert_eq!(rmcp_text(&ascii), "deployed:eu-central1");

    // Non-ASCII UTF-8 value requiring Base64 header encoding.
    let utf8 = client
        .call_tool(
            CallToolRequestParams::new("deploy")
                .with_arguments(object!({ "region": "héllo wörld" })),
        )
        .await
        .expect("rmcp Base64 mirrored header call");
    assert_eq!(rmcp_text(&utf8), "deployed:héllo wörld");

    client.cancel().await.expect("rmcp close");
    shutdown.cancel();
    drain(server).await;
}

// ============================================================================
// 7. 2025-11-25 Cancellation (notifications/cancelled) & Progress
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turbomcp_client_cancel_and_progress_with_rmcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let rmcp_server = RmcpFlowServer::new(ProtocolVersion::V_2025_11_25);
    let cancel_entered = Arc::clone(&rmcp_server.cancel_entered);
    let cancel_observed = Arc::clone(&rmcp_server.cancel_observed);
    let cancel_done = Arc::clone(&rmcp_server.cancel_done);
    let server = tokio::spawn(async move {
        let running = rmcp_server.serve((s_rd, s_wr)).await?;
        running.waiting().await?;
        anyhow::Ok(())
    });

    let (c_rd, c_wr) = split(client_io);
    let transport = LineTransport::new(BufReader::new(c_rd), c_wr, SerdeJsonCodec);
    let client = ClientBuilder::new("turbomcp-cancel-progress", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .connect(transport)
        .await
        .expect("connect");

    // 1) Progress notifications delivered in order.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen);
    let res = client
        .call_tool("progress_job")
        .arguments(Map::new())
        .on_progress(move |p| {
            seen_cb.lock().unwrap().push(p.progress);
        })
        .await
        .expect("progress_job");
    assert_eq!(res.text_content().as_deref(), Some("progressed"));
    assert_eq!(*seen.lock().unwrap(), vec![1.0, 2.0, 3.0]);

    // 2) Dropping an in-flight call emits `notifications/cancelled` observed by rmcp.
    {
        let fut = client.call_tool("slow_cancel").arguments(Map::new());
        tokio::pin!(fut);
        tokio::select! {
            _ = &mut fut => panic!("slow_cancel should not finish before cancellation"),
            () = cancel_entered.notified() => {}
        }
    }

    tokio::time::timeout(WAIT, cancel_done.notified())
        .await
        .expect("rmcp server observed notifications/cancelled");
    assert!(cancel_observed.load(Ordering::SeqCst));

    drop(client);
    drain(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_cancel_and_progress_with_turbomcp_server() {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (s_rd, s_wr) = split(server_io);
    let transport = LineTransport::new(BufReader::new(s_rd), s_wr, SerdeJsonCodec);
    let state = TurboFlowState::default();
    let cancel_entered = Arc::clone(&state.cancel_entered);
    let cancel_observed = Arc::clone(&state.cancel_observed);
    let cancel_done = Arc::clone(&state.cancel_done);
    let dispatcher = TurboFlowServer { state }.into_server().build();
    let server = tokio::spawn(serve(transport, LegacySessionAdapter::new(dispatcher)));

    let handler = RmcpFlowClient::default();
    let progress_seen = Arc::clone(&handler.progress_seen);
    let progress_notify = Arc::clone(&handler.progress_notify);
    let client = handler.serve(client_io).await.expect("rmcp connect");

    // 1) Progress notifications delivered in order.
    let handle = client
        .send_cancellable_request(
            ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new(
                "progress_job",
            ))),
            PeerRequestOptions::no_options(),
        )
        .await
        .expect("send progress_job");
    let reply = handle.await_response().await.expect("progress_job reply");
    let rm::ServerResult::CallToolResult(call_res) = reply else {
        panic!("expected CallToolResult, got {reply:?}");
    };
    assert_eq!(rmcp_text(&call_res), "progressed");
    // rmcp spawns notification callbacks concurrently across tasks; wait until
    // all three progress steps have been recorded.
    let mut got_progress = wait_for_progress(&progress_seen, &progress_notify, 3).await;
    got_progress.sort_by(f64::total_cmp);
    assert_eq!(got_progress, vec![1.0, 2.0, 3.0]);

    // 2) Explicit cancellation emits `notifications/cancelled` observed by turbomcp.
    let cancel_handle = client
        .send_cancellable_request(
            ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new("slow_cancel"))),
            PeerRequestOptions::no_options(),
        )
        .await
        .expect("send slow_cancel");
    tokio::time::timeout(WAIT, cancel_entered.notified())
        .await
        .expect("turbomcp entered slow_cancel");
    let _ = NumberOrString::Number(0);
    cancel_handle
        .cancel(Some("interop cancel".into()))
        .await
        .expect("send notifications/cancelled");

    tokio::time::timeout(WAIT, cancel_done.notified())
        .await
        .expect("turbomcp server observed notifications/cancelled");
    assert!(cancel_observed.load(Ordering::SeqCst));

    client.cancel().await.expect("rmcp close");
    drain(server).await;
}
