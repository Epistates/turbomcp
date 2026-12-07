//! Server cache policy (SEP-2549): configured per-capability defaults surface
//! as the draft wire's `ttlMs`/`cacheScope`, a handler-set policy wins over
//! the default, the unconfigured default stays `0`/`"private"`, and the
//! legacy `2025-11-25` wire (which has no cache fields) is untouched.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use turbomcp_core::{Implementation, JsonRpcMessage, McpResult};
use turbomcp_protocol::neutral::{self, CachePolicy};
use turbomcp_server::{
    CachePolicies, CallToolContext, ListToolsContext, McpServerCore, MethodRouter,
    ReadResourceContext, VersionDispatcher, WithPrompts, WithResources, WithTools,
};
use turbomcp_service::{ServeConfig, Transport, serve_with};

struct MockTransport {
    inbound: mpsc::Receiver<JsonRpcMessage>,
    outbound: mpsc::UnboundedSender<JsonRpcMessage>,
}

impl Transport for MockTransport {
    type Error = std::io::Error;

    async fn send(&mut self, msg: JsonRpcMessage) -> Result<(), Self::Error> {
        self.outbound
            .send(msg)
            .map_err(|_| std::io::Error::other("outbound closed"))
    }

    async fn recv(&mut self) -> Result<Option<JsonRpcMessage>, Self::Error> {
        Ok(self.inbound.recv().await)
    }

    async fn close(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// `override_cache` makes `list_tools` set its own policy (handler wins).
#[derive(Clone)]
struct Catalog {
    override_cache: bool,
}

impl McpServerCore for Catalog {
    fn server_info(&self) -> Implementation {
        Implementation::new("catalog", "0.1.0")
    }
}

impl WithTools for Catalog {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let result = neutral::ListToolsResult::new(vec![]);
        Ok(if self.override_cache {
            result.with_cache(CachePolicy::public(Duration::from_secs(300)))
        } else {
            result
        })
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("ok"))
    }
}

impl WithResources for Catalog {
    async fn list_resources(
        &self,
        _ctx: &turbomcp_server::ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        _params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Ok(neutral::ReadResourceResult::text("mem://a", "hi"))
    }
}

impl WithPrompts for Catalog {
    async fn list_prompts(
        &self,
        _ctx: &turbomcp_server::ListPromptsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        Ok(neutral::ListPromptsResult::new(vec![]))
    }

    async fn get_prompt(
        &self,
        _ctx: &turbomcp_server::GetPromptContext,
        _params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        Ok(neutral::GetPromptResult::new(vec![
            neutral::PromptMessage::user_text("hi"),
        ]))
    }
}

/// Run `frames` through a serve loop over a dispatcher built with `cache` and
/// collect everything the server writes.
async fn run(server: Catalog, cache: Option<CachePolicies>, frames: Vec<Value>) -> Vec<Value> {
    let router = MethodRouter::new()
        .with_tools()
        .with_resources()
        .with_prompts();
    let mut config = turbomcp_server::ServerConfig::new();
    if let Some(cache) = cache {
        config = config.with_cache_policy(cache);
    }
    run_dispatcher(
        VersionDispatcher::with_config(server, router, config),
        frames,
    )
    .await
}

/// Run `frames` through a serve loop over `dispatcher`.
async fn run_dispatcher<S: McpServerCore>(
    dispatcher: VersionDispatcher<S>,
    frames: Vec<Value>,
) -> Vec<Value> {
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let service = turbomcp_server::LegacySessionAdapter::new(dispatcher);
    let transport = MockTransport {
        inbound: in_rx,
        outbound: out_tx,
    };
    let task = tokio::spawn(serve_with(transport, service, ServeConfig::default()));

    for frame in frames {
        in_tx
            .send(serde_json::from_value(frame).expect("valid frame"))
            .await
            .unwrap();
    }
    drop(in_tx);
    task.await.unwrap().expect("serve loop exits cleanly");

    let mut out = Vec::new();
    while let Ok(msg) = out_rx.try_recv() {
        out.push(serde_json::to_value(&msg).unwrap());
    }
    out
}

fn draft_request(id: u64, method: &str, mut params: Value) -> Value {
    params.as_object_mut().expect("object params").insert(
        "_meta".into(),
        json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }),
    );
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn result_of(frames: &[Value], id: u64) -> &Value {
    frames
        .iter()
        .find(|f| f["id"] == json!(id))
        .unwrap_or_else(|| panic!("no response for id {id}: {frames:#?}"))
        .get("result")
        .expect("success result")
}

#[tokio::test]
async fn configured_policy_fills_draft_cacheable_results() {
    let cache = CachePolicies::uniform(CachePolicy::public(Duration::from_secs(60)));
    let frames = run(
        Catalog {
            override_cache: false,
        },
        Some(cache),
        vec![
            draft_request(1, "tools/list", json!({})),
            draft_request(2, "resources/list", json!({})),
            draft_request(3, "resources/read", json!({ "uri": "mem://a" })),
            // The freeze made `ttlMs`/`cacheScope` required on
            // `server/discover`, so a uniform policy reaches it too.
            draft_request(4, "server/discover", json!({})),
        ],
    )
    .await;

    for id in 1..=4 {
        let result = result_of(&frames, id);
        assert_eq!(result["ttlMs"], json!(60_000), "id {id}: {result:#?}");
        assert_eq!(result["cacheScope"], json!("public"), "id {id}");
    }
}

#[tokio::test]
async fn handler_set_policy_wins_over_the_default() {
    let cache = CachePolicies::uniform(CachePolicy::private(Duration::from_secs(1)));
    let frames = run(
        Catalog {
            override_cache: true,
        },
        Some(cache),
        vec![draft_request(1, "tools/list", json!({}))],
    )
    .await;

    let result = result_of(&frames, 1);
    assert_eq!(result["ttlMs"], json!(300_000));
    assert_eq!(result["cacheScope"], json!("public"));
}

#[tokio::test]
async fn unconfigured_default_is_no_cache() {
    let frames = run(
        Catalog {
            override_cache: false,
        },
        None,
        vec![draft_request(1, "tools/list", json!({}))],
    )
    .await;

    let result = result_of(&frames, 1);
    assert_eq!(result["ttlMs"], json!(0));
    assert_eq!(result["cacheScope"], json!("private"));
}

#[tokio::test]
async fn legacy_wire_carries_no_cache_fields() {
    let cache = CachePolicies::uniform(CachePolicy::public(Duration::from_secs(60)));
    let frames = run(
        Catalog {
            override_cache: false,
        },
        Some(cache),
        vec![
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "legacy", "version": "1" },
                }
            }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        ],
    )
    .await;

    let result = result_of(&frames, 2);
    assert!(
        result.get("ttlMs").is_none(),
        "legacy has no ttlMs: {result:#?}"
    );
    assert!(result.get("cacheScope").is_none());
}

/// Per-capability granularity: only the configured surface changes.
#[tokio::test]
async fn per_capability_policies_apply_independently() {
    let cache =
        CachePolicies::default().with_tools_list(CachePolicy::public(Duration::from_secs(30)));
    let frames = run(
        Catalog {
            override_cache: false,
        },
        Some(cache),
        vec![
            draft_request(1, "tools/list", json!({})),
            draft_request(2, "resources/list", json!({})),
        ],
    )
    .await;

    let tools = result_of(&frames, 1);
    assert_eq!(tools["ttlMs"], json!(30_000));
    assert_eq!(tools["cacheScope"], json!("public"));

    let resources = result_of(&frames, 2);
    assert_eq!(resources["ttlMs"], json!(0));
    assert_eq!(resources["cacheScope"], json!("private"));
}

/// Every setter must write its own field.
///
/// `CachePolicies` is five near-identical builder methods over five near-
/// identical fields — the shape that produces a copy-paste bug in which
/// `prompts_list` quietly sets `resources_list`. Giving each capability a
/// distinct TTL makes any such crossing show up as a specific wrong number
/// rather than as "caching still basically works".
#[tokio::test]
async fn each_capability_setter_targets_its_own_method() {
    let secs = |n| CachePolicy::public(Duration::from_secs(n));
    let cache = CachePolicies::default()
        .with_tools_list(secs(1))
        .with_resources_list(secs(2))
        .with_resource_templates_list(secs(3))
        .with_resources_read(secs(4))
        .with_prompts_list(secs(5));
    let frames = run(
        Catalog {
            override_cache: false,
        },
        Some(cache),
        vec![
            draft_request(1, "tools/list", json!({})),
            draft_request(2, "resources/list", json!({})),
            draft_request(3, "resources/templates/list", json!({})),
            draft_request(4, "resources/read", json!({ "uri": "mem://a" })),
            draft_request(5, "prompts/list", json!({})),
        ],
    )
    .await;

    for (id, expected_secs) in [(1, 1), (2, 2), (3, 3), (4, 4), (5, 5)] {
        let result = result_of(&frames, id);
        assert_eq!(
            result["ttlMs"],
            json!(expected_secs * 1000),
            "id {id} got another capability's policy: {result}"
        );
        assert_eq!(result["cacheScope"], json!("public"), "id {id}");
    }
}

/// A tools-only server whose one page carries `policy` (none: the default).
#[derive(Clone)]
struct Mount {
    policy: Option<CachePolicy>,
}

impl McpServerCore for Mount {
    fn server_info(&self) -> Implementation {
        Implementation::new("mount", "0.1.0")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_tools()
    }
}

impl WithTools for Mount {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        let result = neutral::ListToolsResult::new(vec![neutral::Tool::new(
            "t",
            json!({ "type": "object" }),
        )]);
        Ok(match self.policy {
            Some(policy) => result.with_cache(policy),
            None => result,
        })
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("ok"))
    }
}

/// The `tools/list` a composite of `mounts` answers, under `default`.
async fn composed(mounts: &[Option<CachePolicy>], default: CachePolicy) -> Value {
    use turbomcp_server::{Composite, IntoServerBuilder};
    let mut composite = Composite::new(Implementation::new("gateway", "1"));
    for (i, policy) in mounts.iter().enumerate() {
        composite = composite
            .mount(format!("m{i}"), Mount { policy: *policy }.into_server())
            .unwrap();
    }
    let dispatcher = composite
        .into_server()
        .with_cache_policy(CachePolicies::uniform(default))
        .build();
    let frames = run_dispatcher(dispatcher, vec![draft_request(1, "tools/list", json!({}))]).await;
    result_of(&frames, 1).clone()
}

/// A composed page may be cached only as its most restrictive part allows.
#[tokio::test]
async fn a_composed_page_keeps_its_mounts_cache_policies() {
    let public = |s| CachePolicy::public(Duration::from_secs(s));
    let private = |s| CachePolicy::private(Duration::from_secs(s));

    // A mount that varies per caller says `private`: a gateway whose own
    // catalogue is static and `public` mustn't publish it.
    let page = composed(&[None, Some(private(10))], public(60)).await;
    assert_eq!(page["cacheScope"], json!("private"), "{page}");
    assert_eq!(page["ttlMs"], json!(10_000), "{page}");

    // The shortest lifetime of the parts, the default's included.
    let page = composed(&[Some(public(300)), None], public(60)).await;
    assert_eq!(page["cacheScope"], json!("public"), "{page}");
    assert_eq!(page["ttlMs"], json!(60_000), "{page}");

    // A mount that left it to the default (`no cache`) isn't published by
    // another mount's `public`.
    let page = composed(&[Some(public(300)), None], CachePolicy::NO_CACHE).await;
    assert_eq!(page["cacheScope"], json!("private"), "{page}");
    assert_eq!(page["ttlMs"], json!(0), "{page}");

    // Every mount the same: kept, over the default.
    let page = composed(
        &[Some(public(300)), Some(public(300))],
        CachePolicy::NO_CACHE,
    )
    .await;
    assert_eq!(page["cacheScope"], json!("public"), "{page}");
    assert_eq!(page["ttlMs"], json!(300_000), "{page}");

    // No mount set one: the default, as for any server.
    let page = composed(&[None, None], public(60)).await;
    assert_eq!(page["cacheScope"], json!("public"), "{page}");
    assert_eq!(page["ttlMs"], json!(60_000), "{page}");
}
