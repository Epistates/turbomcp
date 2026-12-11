//! The gateway: a `RemoteServer` serves an upstream as if it were local, on
//! every pair of revisions, mounted in a composite under its visibility, with
//! progress, cancellation and change notifications crossing the hop.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use turbomcp::client::{
    CallOptions, ClientBuilder, ClientResult, ConnectMode, ElicitationHandler, NotificationHandler,
    RootsHandler, SamplingHandler, async_trait,
};
use turbomcp::prelude::*;
use turbomcp::proxy::{ProxyError, RemoteServer, Upstream};
use turbomcp::{Composite, ProtocolVersion};
use turbomcp_core::Implementation;

static CANCELLED: AtomicBool = AtomicBool::new(false);

fn who_schema() -> Value {
    json!({ "type": "object", "properties": { "who": { "type": "string" } } })
}

#[derive(Clone)]
struct Upstairs;

#[server(name = "upstairs", version = "2.0.0", instructions = "Upstairs tools.")]
impl Upstairs {
    /// Add two numbers.
    #[tool]
    async fn add(&self, a: i64, b: i64) -> i64 {
        a + b
    }

    /// Reports progress, then answers.
    #[tool]
    async fn crunch(&self, ctx: &CallToolContext) -> String {
        ctx.progress.report(1.0, Some(2.0), Some("half")).await;
        ctx.progress.report(2.0, Some(2.0), Some("done")).await;
        "crunched".into()
    }

    /// Waits until cancelled.
    #[tool]
    async fn wait(&self, ctx: &CallToolContext) -> String {
        // A cancelled handler is dropped, or sees its token, whichever the
        // dispatcher gets to first.
        struct Flag;
        impl Drop for Flag {
            fn drop(&mut self) {
                CANCELLED.store(true, Ordering::SeqCst);
            }
        }
        let _flag = Flag;
        ctx.base.cancellation.cancelled().await;
        "cancelled".into()
    }

    /// Asks the caller three things: to confirm, for a draft, for its roots.
    #[tool]
    async fn interview(&self, ctx: &CallToolContext) -> McpResult<String> {
        let confirmed = ctx
            .client
            .elicit(
                "who",
                neutral::ElicitParams::new("Who is this?", who_schema()),
            )
            .await?;
        let who = confirmed.content.get("who").and_then(Value::as_str);
        let reply = ctx
            .client
            .create_message(
                "draft",
                neutral::CreateMessageParams::new(
                    vec![neutral::SamplingMessage::text(
                        neutral::Role::User,
                        "Draft it",
                    )],
                    50,
                ),
            )
            .await?;
        let draft = match reply.content.first() {
            Some(neutral::SamplingContent::Media(neutral::Content::Text { text, .. })) => {
                text.clone()
            }
            other => format!("{other:?}"),
        };
        let listed = ctx.client.list_roots("roots").await?;
        let roots: Vec<&str> = listed.roots.iter().map(|r| r.uri.as_str()).collect();
        // What the caller said beyond the spec, at the top of each answer and
        // on a root: each must survive the hop to here.
        let vendor = |extra: &Map<String, Value>| {
            extra
                .get("x-vendor")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_owned()
        };
        let root_extra = listed
            .roots
            .first()
            .map_or("-".into(), |r| vendor(&r.extra));
        Ok(format!(
            "who={} draft={draft} roots={} extras={},{},{},{root_extra}",
            who.unwrap_or("nobody"),
            roots.join(","),
            vendor(&confirmed.extra),
            vendor(&reply.extra),
            vendor(&listed.extra),
        ))
    }

    /// For operators only.
    #[tool(tags("internal"))]
    async fn reindex(&self) -> String {
        "reindexed".into()
    }

    /// Greet someone.
    #[prompt]
    async fn greet(&self, name: String) -> String {
        format!("Hello, {name}!")
    }

    #[resource("config://app", mime_type = "application/json")]
    async fn config(&self) -> String {
        "{\"debug\":false}".into()
    }
}

/// Asks who is calling, with two calls in flight.
#[derive(Clone)]
struct Pair {
    together: Arc<tokio::sync::Barrier>,
    /// Hold each call after its question is judged (answered or refused),
    /// until both have been: one call alone in flight is unambiguous. (Not
    /// under MRTR, which re-executes a call after it asked.)
    hold_after_asking: bool,
}

impl Pair {
    fn new(hold_after_asking: bool) -> Self {
        Self {
            together: Arc::new(tokio::sync::Barrier::new(2)),
            hold_after_asking,
        }
    }
}

#[server(name = "pair", version = "1.0.0")]
impl Pair {
    /// Asks who is calling once both calls are in flight.
    #[tool]
    async fn who(&self, ctx: &CallToolContext) -> McpResult<String> {
        self.together.wait().await;
        let outcome = ctx
            .client
            .elicit(
                "who",
                neutral::ElicitParams::new("Who is this?", who_schema()),
            )
            .await;
        // Both calls stay in flight until both questions have been judged,
        // answered or refused: one that finished first would leave the
        // other's question unambiguous (one call in flight), and its
        // caller rightly asked.
        if self.hold_after_asking {
            self.together.wait().await;
        }
        let outcome = outcome?;
        Ok(match outcome.content.get("who").and_then(Value::as_str) {
            Some(who) if outcome.accepted() => who.to_owned(),
            _ => format!("{:?}", outcome.action),
        })
    }
}

/// Only tools.
#[derive(Clone)]
struct ToolsOnly;

#[server(name = "tools-only", version = "1.0.0")]
impl ToolsOnly {
    /// Echo.
    #[tool]
    async fn echo(&self, text: String) -> String {
        text
    }
}

/// `server` upstream of a `RemoteServer`, in memory, speaking `mode`.
async fn remote<S: turbomcp::testing::TestServer>(server: S, mode: ConnectMode) -> RemoteServer
where
    S::Handle: 'static,
{
    use turbomcp::Serve as _;
    let (server_end, client_end) = turbomcp::memory::pair();
    let handle = server.into_handle();
    tokio::spawn(async move {
        let _ = server_end.serve(handle).await;
    });
    RemoteServer::over(
        "upstairs",
        ClientBuilder::new("gateway", "1.0.0").with_connect_mode(mode),
        client_end,
    )
    .await
    .expect("connected upstream")
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_server_bridges_every_pair_of_revisions() {
    for upstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
        for downstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
            let remote = remote(Upstairs.into_server(), upstream).await;
            let client = turbomcp::testing::connect(
                remote.clone().into_server(),
                ClientBuilder::new("agent", "1.0.0").with_connect_mode(downstream),
            )
            .await
            .expect("downstream handshake");
            let pair = format!("{upstream:?} upstream, {downstream:?} downstream");
            assert_eq!(client.server_info().unwrap().name, "upstairs", "{pair}");
            assert_eq!(client.instructions(), Some("Upstairs tools."), "{pair}");

            let result = client
                .call_tool("add")
                .arguments(args(json!({ "a": 2, "b": 3 })))
                .await
                .unwrap_or_else(|e| panic!("{pair}: {e}"));
            assert_eq!(result.text_content().as_deref(), Some("5"), "{pair}");

            let prompt = client
                .get_prompt("greet")
                .arguments(BTreeMap::from([("name".into(), "Ada".into())]))
                .await
                .unwrap_or_else(|e| panic!("{pair}: {e}"));
            assert!(format!("{prompt:?}").contains("Hello, Ada!"), "{pair}");

            let read = client
                .read_resource("config://app")
                .await
                .unwrap_or_else(|e| panic!("{pair}: {e}"));
            assert!(format!("{read:?}").contains("debug"), "{pair}");

            // An unknown tool is unknown downstream too, as a protocol error.
            let unknown = client
                .call_tool("nope")
                .arguments(Map::new())
                .await
                .unwrap_err();
            assert!(unknown.to_string().contains("nope"), "{pair}: {unknown}");
        }
    }
}

#[tokio::test]
async fn capabilities_follow_the_upstream() {
    let remote = remote(ToolsOnly.into_server(), ConnectMode::Stateless).await;
    assert!(remote.capabilities().prompts.is_none());
    let client = turbomcp::testing::connect(remote.into_server(), ClientBuilder::new("a", "1"))
        .await
        .unwrap();
    let caps = client.server_capabilities();
    assert!(caps.tools.is_some());
    assert!(caps.prompts.is_none() && caps.resources.is_none());
}

/// `server` upstream of a `RemoteServer` built by `configure`.
async fn remote_with<S: turbomcp::testing::TestServer>(
    server: S,
    configure: impl FnOnce(turbomcp::proxy::RemoteServerBuilder) -> turbomcp::proxy::RemoteServerBuilder,
) -> RemoteServer
where
    S::Handle: 'static,
{
    use turbomcp::Serve as _;
    let (server_end, client_end) = turbomcp::memory::pair();
    let handle = server.into_handle();
    tokio::spawn(async move {
        let _ = server_end.serve(handle).await;
    });
    let once = Mutex::new(Some(client_end));
    configure(RemoteServer::dial("upstairs", move || {
        let end = once.lock().unwrap().take();
        async move { end.ok_or_else(|| std::io::Error::other("used")) }
    }))
    .connect()
    .await
    .expect("connected upstream")
}

/// The gateway's policy judges tags the gateway gave, not the upstream: an
/// upstream that tagged its own tool `public` (or left `admin` off) would
/// otherwise decide what callers see. Its tags count only when trusted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_tags_count_only_when_the_gateway_trusts_them() {
    let names = |remote: RemoteServer| async move {
        let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
            .mount("up", remote.into_server())
            .unwrap()
            .into_server()
            .with_visibility(Arc::new(
                turbomcp::visibility::Visibility::new().with_hidden_tags(["internal"]),
            ));
        let client = turbomcp::testing::connect(gateway, ClientBuilder::new("agent", "1.0.0"))
            .await
            .unwrap();
        client
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
    };
    let untrusted = names(remote_with(Upstairs.into_server(), |b| b).await).await;
    assert!(
        untrusted.contains(&"up__reindex".to_owned()),
        "{untrusted:?}"
    );
    let tagged =
        names(remote_with(Upstairs.into_server(), |b| b.with_tags(["internal"])).await).await;
    assert!(tagged.is_empty(), "the gateway tagged them all: {tagged:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_composite_mounts_a_remote_beside_local_tools_under_its_visibility() {
    let remote = remote_with(Upstairs.into_server(), |b| {
        b.with_trusted_upstream_tags(true)
    })
    .await;
    let gateway = Composite::new(Implementation::new("gateway", "1.0.0"))
        .mount("up", remote.into_server())
        .unwrap()
        .mount("local", ToolsOnly.into_server())
        .unwrap()
        .into_server()
        .with_visibility(Arc::new(
            turbomcp::visibility::Visibility::new().with_hidden_tags(["internal"]),
        ));
    let client = turbomcp::testing::connect(gateway, ClientBuilder::new("agent", "1.0.0"))
        .await
        .unwrap();
    let names: Vec<String> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(names.contains(&"up__add".to_owned()), "{names:?}");
    assert!(names.contains(&"local__echo".to_owned()), "{names:?}");
    assert!(
        !names.iter().any(|n| n.contains("reindex")),
        "the upstream's internal tool is hidden: {names:?}"
    );
    let result = client
        .call_tool("up__add")
        .arguments(args(json!({ "a": 20, "b": 22 })))
        .await
        .unwrap();
    assert_eq!(result.text_content().as_deref(), Some("42"));
    // Hidden means unreachable, and indistinguishable from absent.
    let hidden = client
        .call_tool("up__reindex")
        .arguments(Map::new())
        .await
        .unwrap_err();
    let absent = client
        .call_tool("up__nothing")
        .arguments(Map::new())
        .await
        .unwrap_err();
    assert_eq!(
        hidden.to_string().replace("reindex", "X"),
        absent.to_string().replace("nothing", "X")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_crosses_the_hop() {
    let remote = remote(Upstairs.into_server(), ConnectMode::Stateless).await;
    let client = turbomcp::testing::connect(remote.into_server(), ClientBuilder::new("a", "1"))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let options = CallOptions::new().on_progress(move |p| sink.lock().unwrap().push(p.message));
    let result = client
        .call_tool("crunch")
        .arguments(Map::new())
        .options(&options)
        .await
        .unwrap();
    assert_eq!(result.text_content().as_deref(), Some("crunched"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while seen.lock().unwrap().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "progress lost");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        *seen.lock().unwrap(),
        [Some("half".to_owned()), Some("done".to_owned())]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_crosses_the_hop() {
    let remote = remote(Upstairs.into_server(), ConnectMode::Stateful).await;
    let client = turbomcp::testing::connect(
        remote.into_server(),
        ClientBuilder::new("a", "1").with_connect_mode(ConnectMode::Stateful),
    )
    .await
    .unwrap();
    let options = CallOptions::new().with_timeout(Duration::from_millis(200));
    assert!(
        client
            .call_tool("wait")
            .arguments(Map::new())
            .options(&options)
            .await
            .is_err()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !CANCELLED.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the upstream call was never cancelled"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Collects the notifications the downstream client hears.
#[derive(Clone, Default)]
struct Heard(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl NotificationHandler for Heard {
    async fn on_notification(&self, method: String, _params: Option<Value>) {
        self.0.lock().unwrap().push(method);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_changes_reach_downstream_clients() {
    let upstream = Upstairs
        .into_server()
        .layer(tower::layer::util::Identity::new());
    let upstream_notifier = upstream.notifier();
    let remote = remote(upstream, ConnectMode::Stateful).await;

    let downstream = remote
        .clone()
        .into_server()
        .layer(tower::layer::util::Identity::new());
    remote.forward_changes_to(downstream.notifier());
    let heard = Heard::default();
    let client = turbomcp::testing::connect(
        downstream,
        ClientBuilder::new("a", "1")
            .with_connect_mode(ConnectMode::Stateful)
            .with_notifications(heard.clone()),
    )
    .await
    .unwrap();
    assert_eq!(client.protocol_version(), &ProtocolVersion::V2025_11_25);

    upstream_notifier.tools_list_changed();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !heard
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|m| m == "notifications/tools/list_changed")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the change was lost"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn an_upstream_that_cannot_start_says_so() {
    let err = RemoteServer::connect(Upstream::stdio("/nonexistent/mcp-server", ["--x"]))
        .await
        .unwrap_err();
    assert!(matches!(err, ProxyError::Spawn { .. }), "{err}");
}

/// A downstream caller: answers every question as `name`.
#[derive(Clone)]
struct Caller(&'static str);

#[async_trait]
impl ElicitationHandler for Caller {
    async fn elicit(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        _request: neutral::ElicitParams,
    ) -> turbomcp::client::ClientResult<neutral::ElicitOutcome> {
        let mut outcome = neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            args(json!({ "who": self.0 })),
        );
        outcome.extra.insert("x-vendor".into(), json!("e"));
        Ok(outcome)
    }
}

#[async_trait]
impl SamplingHandler for Caller {
    async fn create_message(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult> {
        let mut result = neutral::CreateMessageResult::text("model", format!("by {}", self.0));
        result.extra.insert("x-vendor".into(), json!("s"));
        Ok(result)
    }
}

#[async_trait]
impl RootsHandler for Caller {
    async fn list_roots(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
    ) -> ClientResult<neutral::ListRootsResult> {
        let mut root = neutral::Root::new(format!("file:///{}", self.0)).unwrap();
        root.extra.insert("x-vendor".into(), json!("o"));
        let mut listed = neutral::ListRootsResult::new(vec![root]);
        listed.extra.insert("x-vendor".into(), json!("r"));
        Ok(listed)
    }
}

fn caller(name: &'static str, mode: ConnectMode) -> ClientBuilder {
    ClientBuilder::new(name, "1.0.0")
        .with_connect_mode(mode)
        .with_elicitation(Caller(name))
        .with_sampling(Caller(name))
        .with_roots(Caller(name))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_questions_reach_the_caller_on_every_pair_of_revisions() {
    for upstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
        for downstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
            let remote = remote_with(Upstairs.into_server(), |b| {
                b.with_client(move |c| c.with_connect_mode(upstream))
                    .with_key(turbomcp::proxy::UpstreamKey::Global)
                    .with_forward_sampling(true)
                    .with_forward_roots(true)
            })
            .await;
            let client =
                turbomcp::testing::connect(remote.into_server(), caller("ada", downstream))
                    .await
                    .unwrap();
            let pair = format!("{upstream:?} upstream, {downstream:?} downstream");
            let result = client
                .call_tool("interview")
                .arguments(Map::new())
                .await
                .unwrap_or_else(|e| panic!("{pair}: {e}"));
            assert_eq!(
                result.text_content().as_deref(),
                Some("who=ada draft=by ada roots=file:///ada extras=e,s,r,o"),
                "{pair}"
            );
        }
    }
}

/// `who` called by `ada` and `bob` at once, through `remote`: each answer,
/// or what the failure said.
async fn ada_and_bob(
    remote: &RemoteServer,
    downstream: ConnectMode,
) -> (Result<String, String>, Result<String, String>) {
    let ada = turbomcp::testing::connect(
        remote.clone().into_server().with_verbose_internal_errors(),
        caller("ada", downstream),
    )
    .await
    .unwrap();
    let bob = turbomcp::testing::connect(
        remote.clone().into_server().with_verbose_internal_errors(),
        caller("bob", downstream),
    )
    .await
    .unwrap();
    let (a, b) = tokio::join!(
        ada.call_tool("who").arguments(Map::new()),
        bob.call_tool("who").arguments(Map::new()),
    );
    let text = |r: ClientResult<neutral::CallToolResult>| match r {
        Ok(r) if !r.is_error => Ok(r.text_content().unwrap_or_default()),
        Ok(r) => Err(r.text_content().unwrap_or_default()),
        Err(e) => Err(e.to_string()),
    };
    (text(a), text(b))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_callers_each_get_their_own_questions() {
    // A `2026-07-28` upstream returns each call's questions in its own result.
    for downstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
        let remote = remote(Pair::new(false).into_server(), ConnectMode::Stateless).await;
        let (a, b) = ada_and_bob(&remote, downstream).await;
        assert_eq!(
            (a.as_deref(), b.as_deref()),
            (Ok("ada"), Ok("bob")),
            "{downstream:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unattributable_question_is_refused_not_guessed() {
    // A `2025-11-25` upstream on a pipe says nothing about whose call an
    // `elicitation/create` is. With two in flight, neither caller is asked,
    // and the upstream hears an error, not a user who declined.
    let remote = remote(
        Pair::new(true).into_server().with_verbose_internal_errors(),
        ConnectMode::Stateful,
    )
    .await;
    let (a, b) = ada_and_bob(&remote, ConnectMode::Stateful).await;
    for answer in [a, b] {
        let refusal = answer.expect_err("nobody was asked, so nobody answered");
        assert!(refusal.contains("cannot tell which caller"), "{refusal}");
    }
}

/// Scope-gated upstream tools.
#[derive(Clone)]
struct Guarded;

#[server(name = "guarded", version = "1.0.0")]
impl Guarded {
    /// For admins.
    #[tool(scopes("admin"))]
    async fn purge(&self) -> String {
        "purged".into()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_scopes_reach_the_gateway_only_when_it_enforces_them() {
    for enforce in [false, true] {
        use turbomcp::Serve as _;
        use turbomcp::testing::TestServer as _;
        let (server_end, client_end) = turbomcp::memory::pair();
        let handle = Guarded.into_server().into_handle();
        tokio::spawn(async move {
            let _ = server_end.serve(handle).await;
        });
        let once = Mutex::new(Some(client_end));
        let remote = RemoteServer::dial("guarded", move || {
            let end = once.lock().unwrap().take();
            async move { end.ok_or_else(|| std::io::Error::other("used")) }
        })
        .with_upstream_scope_enforcement(enforce)
        .connect()
        .await
        .unwrap();
        let client = turbomcp::testing::connect(remote.into_server(), ClientBuilder::new("a", "1"))
            .await
            .unwrap();
        let tools = client.list_all_tools().await.unwrap();
        let purge = tools.iter().find(|t| t.name == "purge");
        let declared = purge.is_some_and(|t| t.meta.contains_key("io.turbomcp/scopes"));
        // Listed either way (no visibility policy here); its scopes come
        // along only for the gateway to enforce.
        assert!(purge.is_some(), "enforce={enforce}");
        assert_eq!(declared, enforce, "enforce={enforce}");
    }
}

/// A downstream client's resource subscription reaches the upstream, on
/// either upstream revision, and the upstream's update comes back down. The
/// gateway used to answer `resources/subscribe` itself and subscribe to
/// nothing upstream, so no update ever arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_through_the_gateway_reaches_the_upstream() {
    for mode in [ConnectMode::Stateful, ConnectMode::Stateless] {
        let upstream = Upstairs
            .into_server()
            .layer(tower::layer::util::Identity::new());
        let upstream_notifier = upstream.notifier();
        let remote = remote(upstream, mode).await;
        let downstream = remote
            .clone()
            .into_server()
            .layer(tower::layer::util::Identity::new());
        remote.forward_changes_to(downstream.notifier());
        let heard = Heard::default();
        let client = turbomcp::testing::connect(
            downstream,
            ClientBuilder::new("a", "1")
                .with_connect_mode(ConnectMode::Stateful)
                .with_notifications(heard.clone()),
        )
        .await
        .unwrap();
        assert!(
            client
                .server_capabilities()
                .resources
                .as_ref()
                .is_some_and(|r| r.subscribe),
            "the upstream offers subscriptions, so the gateway does"
        );
        client.subscribe_resource("config://app").await.unwrap();

        // The upstream subscription is made off the request path; keep
        // announcing until it is in place.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            upstream_notifier.resource_updated("config://app").await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            if heard
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == "notifications/resources/updated")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{mode:?} upstream: the update never came down"
            );
        }
    }
}

/// Ends the first `subscriptions/listen` stream that watches `config://app`
/// gracefully, shortly after it opens, as a load balancer closing an idle
/// response or a server shedding its streams would. Counts the streams
/// that watch it.
#[derive(Clone)]
struct EndFirstWatch<S> {
    inner: S,
    watches: Arc<std::sync::atomic::AtomicUsize>,
}

impl<S> tower::Layer<S> for EndFirstWatch<()> {
    type Service = EndFirstWatch<S>;

    fn layer(&self, inner: S) -> EndFirstWatch<S> {
        EndFirstWatch {
            inner,
            watches: Arc::clone(&self.watches),
        }
    }
}

impl<S> tower::Service<turbomcp::McpRequest> for EndFirstWatch<S>
where
    S: tower::Service<
            turbomcp::McpRequest,
            Response = Option<turbomcp::JsonRpcMessage>,
            Error = turbomcp::ProtocolError,
        >,
    S::Future: Send + 'static,
{
    type Response = Option<turbomcp::JsonRpcMessage>;
    type Error = turbomcp::ProtocolError;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: turbomcp::McpRequest) -> Self::Future {
        let end = match &req.message {
            turbomcp::JsonRpcMessage::Request(r)
                if r.method == "subscriptions/listen"
                    && r.params
                        .as_ref()
                        .is_some_and(|p| p.to_string().contains("config://app"))
                    && self.watches.fetch_add(1, Ordering::SeqCst) == 0 =>
            {
                Some(r.id.clone())
            }
            _ => None,
        };
        let call = self.inner.call(req);
        Box::pin(async move {
            match end {
                // The server answers a listen request only to end its
                // stream: acknowledged, it says nothing more.
                Some(id) => {
                    let answered = call.await?;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(answered
                        .or_else(|| Some(turbomcp::JsonRpcResponse::success(id, json!({})).into())))
                }
                None => call.await,
            }
        })
    }
}

/// A `2026-07-28` upstream's `subscriptions/listen` stream that ends while
/// the connection lives is opened again, so the upstream's updates keep
/// coming down. The gateway used to open it only when the watched set
/// changed, so after the first stream ended it relayed nothing more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_upstream_listen_stream_is_reopened() {
    let watches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream = Upstairs.into_server().layer(EndFirstWatch {
        inner: (),
        watches: Arc::clone(&watches),
    });
    let upstream_notifier = upstream.notifier();
    let remote = remote(upstream, ConnectMode::Stateless).await;
    let downstream = remote
        .clone()
        .into_server()
        .layer(tower::layer::util::Identity::new());
    remote.forward_changes_to(downstream.notifier());
    let heard = Heard::default();
    let client = turbomcp::testing::connect(
        downstream,
        ClientBuilder::new("a", "1")
            .with_connect_mode(ConnectMode::Stateful)
            .with_notifications(heard.clone()),
    )
    .await
    .unwrap();
    client.subscribe_resource("config://app").await.unwrap();

    // The first stream watched the URI, then ended; a second one opens.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while watches.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the stream was never reopened"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // What the gateway announces on reopening (it can't know what it
    // missed) is not what this test is after: the upstream's own update is.
    tokio::time::sleep(Duration::from_millis(300)).await;
    heard.0.lock().unwrap().clear();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        upstream_notifier.resource_updated("config://app").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        if heard
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|m| m == "notifications/resources/updated")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no update came down once the first stream ended"
        );
    }
}

/// `ToolsOnly`, redeployed.
#[derive(Clone)]
struct ToolsOnlyV2;

#[server(name = "tools-only", version = "2.0.0")]
impl ToolsOnlyV2 {
    /// Echo, louder.
    #[tool]
    async fn echo(&self, text: String) -> String {
        text.to_uppercase()
    }
}

/// An upstream that comes back changed after its connection dies: the
/// gateway reconnects, and its downstream clients are told to list again
/// rather than keep the catalog of a server that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_upstream_after_a_reconnect_is_announced() {
    use turbomcp::Serve as _;
    use turbomcp::testing::TestServer as _;
    let (first_server, first_client) = turbomcp::memory::pair();
    let first = tokio::spawn(async move {
        let _ = first_server
            .serve(ToolsOnly.into_server().into_handle())
            .await;
    });
    let (second_server, second_client) = turbomcp::memory::pair();
    tokio::spawn(async move {
        let _ = second_server
            .serve(ToolsOnlyV2.into_server().into_handle())
            .await;
    });
    let ends = Mutex::new(vec![second_client, first_client]);
    let remote = RemoteServer::dial("upstairs", move || {
        let end = ends.lock().unwrap().pop();
        async move { end.ok_or_else(|| std::io::Error::other("used")) }
    })
    .connect()
    .await
    .unwrap();
    let downstream = remote
        .clone()
        .into_server()
        .layer(tower::layer::util::Identity::new());
    remote.forward_changes_to(downstream.notifier());
    let heard = Heard::default();
    let client = turbomcp::testing::connect(
        downstream,
        ClientBuilder::new("a", "1")
            .with_connect_mode(ConnectMode::Stateful)
            .with_notifications(heard.clone()),
    )
    .await
    .unwrap();
    let echo = || {
        client
            .call_tool("echo")
            .arguments(args(json!({ "text": "hi" })))
    };
    assert_eq!(echo().await.unwrap().text_content().as_deref(), Some("hi"));

    first.abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(result) = echo().await
            && result.text_content().as_deref() == Some("HI")
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never reconnected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !heard
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|m| m == "notifications/tools/list_changed")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the change was never announced"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Asks one question.
#[derive(Clone)]
struct Asker;

#[server(name = "asker", version = "1.0.0")]
impl Asker {
    /// Asks who is calling.
    #[tool]
    async fn ask(&self, ctx: &CallToolContext) -> McpResult<String> {
        let outcome = ctx
            .client
            .elicit(
                "who",
                neutral::ElicitParams::new("Who is this?", who_schema()),
            )
            .await?;
        Ok(format!("{:?}", outcome.action))
    }
}

/// Keeps the messages it was asked.
#[derive(Clone, Default)]
struct Asked(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl ElicitationHandler for Asked {
    async fn elicit(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        request: neutral::ElicitParams,
    ) -> turbomcp::client::ClientResult<neutral::ElicitOutcome> {
        self.0.lock().unwrap().push(request.message);
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            args(json!({ "who": "ada" })),
        ))
    }
}

/// A forwarded question names the upstream asking it, so a user of a
/// gateway over several can tell which one wants something of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forwarded_question_names_its_upstream() {
    for attribute in [true, false] {
        let remote = remote_with(Asker.into_server(), |b| {
            b.with_question_attribution(attribute)
        })
        .await;
        let asked = Asked::default();
        let client = turbomcp::testing::connect(
            remote.into_server(),
            ClientBuilder::new("ada", "1.0.0").with_elicitation(asked.clone()),
        )
        .await
        .unwrap();
        client.call_tool("ask").arguments(Map::new()).await.unwrap();
        let expected = if attribute {
            "upstairs: Who is this?"
        } else {
            "Who is this?"
        };
        assert_eq!(asked.0.lock().unwrap().as_slice(), [expected]);
    }
}

/// The resources `resources/updated` named, in order.
#[derive(Clone, Default)]
struct Updated(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl NotificationHandler for Updated {
    async fn on_notification(&self, method: String, params: Option<Value>) {
        if method == "notifications/resources/updated"
            && let Some(uri) = params.as_ref().and_then(|p| p["uri"].as_str())
        {
            self.0.lock().unwrap().push(uri.to_owned());
        }
    }
}

/// An upstream announces changes only to resources it serves: URIs aren't
/// prefixed in a composite, so otherwise one upstream could announce
/// changes to another's, sending every subscriber to re-read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_cannot_announce_another_servers_resource() {
    let upstream = Upstairs
        .into_server()
        .layer(tower::layer::util::Identity::new());
    let upstream_notifier = upstream.notifier();
    let remote = remote(upstream, ConnectMode::Stateful).await;
    let downstream = remote
        .clone()
        .into_server()
        .layer(tower::layer::util::Identity::new());
    remote.forward_changes_to(downstream.notifier());
    let updated = Updated::default();
    let client = turbomcp::testing::connect(
        downstream,
        ClientBuilder::new("a", "1")
            .with_connect_mode(ConnectMode::Stateful)
            .with_notifications(updated.clone()),
    )
    .await
    .unwrap();
    client
        .subscribe_resource("elsewhere://theirs")
        .await
        .unwrap();
    client.subscribe_resource("config://app").await.unwrap();

    // Each round announces the foreign URI first; updates are checked in
    // order, so once the upstream's own arrives the foreign one was judged.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !updated
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|u| u == "config://app")
    {
        upstream_notifier
            .resource_updated("elsewhere://theirs")
            .await;
        upstream_notifier.resource_updated("config://app").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            tokio::time::Instant::now() < deadline,
            "the upstream's own update never came"
        );
    }
    let updated = updated.0.lock().unwrap();
    assert!(
        !updated.iter().any(|u| u == "elsewhere://theirs"),
        "{updated:?}"
    );
}

/// Sampling runs the caller's model on the upstream's prompt, and roots name
/// the caller's files: neither is offered upstream unless the gateway says
/// so. Elicitation, which a person answers, is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sampling_and_roots_reach_the_caller_only_when_allowed() {
    let remote = remote(Upstairs.into_server(), ConnectMode::Stateful).await;
    let client =
        turbomcp::testing::connect(remote.into_server(), caller("ada", ConnectMode::Stateful))
            .await
            .unwrap();
    let refused = match client.call_tool("interview").arguments(Map::new()).await {
        Ok(result) => {
            assert!(result.is_error, "{result:?}");
            result.text_content().unwrap_or_default()
        }
        Err(e) => e.to_string(),
    };
    assert!(refused.to_lowercase().contains("sampling"), "{refused}");
}

#[derive(Clone)]
struct Vendor;

#[server(name = "vendor", version = "1.0.0")]
impl Vendor {
    /// Answers with a key no revision of the spec defines.
    #[tool]
    async fn traced(&self) -> neutral::CallToolResult {
        let mut result = neutral::CallToolResult::text("ok");
        result.extra.insert(
            "x-vendor-trace".into(),
            json!({ "span": "abc", "hops": [1, 2] }),
        );
        result
    }
}

/// A result's top-level key that no revision defines (`schema.ts`:
/// `[key: string]: unknown`) reaches the caller through the gateway, on every
/// pair of revisions, instead of being dropped by the typed hop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vendor_key_on_a_result_crosses_the_gateway() {
    for upstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
        for downstream in [ConnectMode::Stateless, ConnectMode::Stateful] {
            let remote = remote(Vendor.into_server(), upstream).await;
            let client = turbomcp::testing::connect(
                remote.into_server(),
                ClientBuilder::new("agent", "1.0.0").with_connect_mode(downstream),
            )
            .await
            .expect("downstream handshake");
            let result = client
                .call_tool("traced")
                .arguments(Map::new())
                .await
                .unwrap();
            assert_eq!(
                result.extra.get("x-vendor-trace"),
                Some(&json!({ "span": "abc", "hops": [1, 2] })),
                "{upstream:?} upstream, {downstream:?} downstream"
            );
        }
    }
}

/// Reports the trace context its caller sent.
#[derive(Clone)]
struct Traced;

#[server(name = "traced", version = "1.0.0")]
impl Traced {
    #[tool]
    async fn context(&self, ctx: &CallToolContext) -> String {
        let tc = ctx.base.trace_context.clone();
        json!({
            "traceparent": tc.as_ref().map(|t| t.traceparent.clone()),
            "tracestate": tc.as_ref().and_then(|t| t.tracestate.clone()),
            "baggage": tc.and_then(|t| t.baggage),
        })
        .to_string()
    }
}

/// A call's `traceparent` and `tracestate` reach the upstream, so its spans
/// join the caller's trace. Its `baggage`, key-value data the caller chose,
/// reaches it only when the gateway is told to pass it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_context_crosses_the_hop_and_baggage_only_when_asked() {
    use turbomcp_core::meta::keys;
    const PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    for forward in [false, true] {
        let remote =
            remote_with(Traced.into_server(), |b| b.with_baggage_forwarding(forward)).await;
        let client =
            turbomcp::testing::connect(remote.into_server(), ClientBuilder::new("agent", "1"))
                .await
                .unwrap();
        let options = CallOptions::new()
            .with_meta(keys::TRACEPARENT, json!(PARENT))
            .with_meta(keys::TRACESTATE, json!("vendor=1"))
            .with_meta(keys::BAGGAGE, json!("tenant=acme"));
        let result = client
            .call_tool("context")
            .arguments(Map::new())
            .options(&options)
            .await
            .unwrap();
        let seen: Value = serde_json::from_str(&result.text_content().unwrap()).unwrap();
        assert_eq!(seen["traceparent"], PARENT, "forward={forward}");
        assert_eq!(seen["tracestate"], "vendor=1", "forward={forward}");
        if forward {
            assert_eq!(seen["baggage"], "tenant=acme");
        } else {
            assert_eq!(
                seen["baggage"],
                Value::Null,
                "baggage is passed on only when asked"
            );
        }
    }
}

/// A resource subscription goes upstream only to an upstream that serves
/// the URI. URIs aren't prefixed in a composite, so every mount is asked to
/// watch every URI a client subscribes to; passed on as is, a URI one
/// upstream serves (a user's file, a document id) would reach every other
/// upstream, third parties included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_reaches_only_an_upstream_that_serves_it() {
    for mode in [ConnectMode::Stateful, ConnectMode::Stateless] {
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&asked);
        let upstream = Upstairs
            .into_server()
            .layer(tower::util::MapRequestLayer::new(
                move |req: turbomcp::McpRequest| {
                    if let turbomcp::JsonRpcMessage::Request(r) = &req.message
                        && matches!(
                            r.method.as_str(),
                            "resources/subscribe" | "subscriptions/listen"
                        )
                    {
                        record
                            .lock()
                            .unwrap()
                            .push(serde_json::to_string(&r.params).unwrap());
                    }
                    req
                },
            ));
        let remote = remote(upstream, mode).await;
        let client = turbomcp::testing::connect(
            remote.clone().into_server(),
            ClientBuilder::new("a", "1").with_connect_mode(ConnectMode::Stateful),
        )
        .await
        .unwrap();
        client
            .subscribe_resource("elsewhere://theirs")
            .await
            .unwrap();
        client.subscribe_resource("config://app").await.unwrap();

        // Watches are synced in the order they came: once the upstream's own
        // URI reached it, the foreign one was judged.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !asked
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("config://app"))
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{mode:?} upstream: its own URI was never subscribed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let asked = asked.lock().unwrap();
        assert!(
            !asked.iter().any(|p| p.contains("elsewhere://theirs")),
            "{mode:?} upstream was asked to watch a URI it doesn't serve: {asked:?}"
        );
    }
}

/// Sends the caller to a sign-in page, under a fixed elicitation id. With
/// `fresh`, each run's URL carries a new state token, as an OAuth-style
/// flow's does.
#[derive(Clone)]
struct SignIn {
    fresh: bool,
    runs: Arc<std::sync::atomic::AtomicUsize>,
}

#[server(name = "sign-in", version = "1.0.0")]
impl SignIn {
    /// Asks the caller to sign in.
    #[tool]
    async fn sign_in(&self, ctx: &CallToolContext) -> McpResult<String> {
        let run = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        let url = if self.fresh {
            format!("https://auth.example/sign-in?state={run}")
        } else {
            "https://auth.example/sign-in".to_owned()
        };
        let outcome = ctx
            .client
            .elicit_url(
                "sign-in",
                neutral::ElicitUrlParams::new("Sign in", url).with_elicitation_id("fixed-id"),
            )
            .await?;
        Ok(format!("{:?}", outcome.action))
    }
}

/// Accepts every URL it is sent to, keeping them.
#[derive(Clone, Default)]
struct Visits(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl ElicitationHandler for Visits {
    async fn elicit(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        _request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Decline,
            Map::new(),
        ))
    }

    fn supports_url_mode(&self) -> bool {
        true
    }

    async fn elicit_url(
        &self,
        _ctx: &turbomcp::client::HandlerContext,
        request: neutral::ElicitUrlParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        self.0.lock().unwrap().push(request.url);
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            Map::new(),
        ))
    }
}

/// A `2026-07-28` caller answers a bridged URL elicitation on its retry,
/// which runs the upstream call again: an upstream that keeps its
/// elicitation id finds it free, and the call completes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retried_url_elicitation_may_reuse_its_id() {
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let remote = remote(
        SignIn {
            fresh: false,
            runs: Arc::clone(&runs),
        }
        .into_server(),
        ConnectMode::Stateful,
    )
    .await;
    let visits = Visits::default();
    let client = turbomcp::testing::connect(
        remote.into_server().with_verbose_internal_errors(),
        ClientBuilder::new("ada", "1.0.0")
            .with_connect_mode(ConnectMode::Stateless)
            .with_elicitation(visits.clone()),
    )
    .await
    .unwrap();
    let result = client
        .call_tool("sign_in")
        .arguments(Map::new())
        .await
        .unwrap();
    assert_eq!(
        result.text_content().as_deref(),
        Some("Accept"),
        "{result:?}"
    );
    assert_eq!(visits.0.lock().unwrap().len(), 1);
}

/// The caller's consent to one URL is never replayed as consent to another:
/// a retry whose URL changed puts the new URL to the caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn consent_to_one_url_is_not_consent_to_another() {
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let remote = remote(
        SignIn {
            fresh: true,
            runs: Arc::clone(&runs),
        }
        .into_server(),
        ConnectMode::Stateful,
    )
    .await;
    let visits = Visits::default();
    let client = turbomcp::testing::connect(
        remote.into_server().with_verbose_internal_errors(),
        ClientBuilder::new("ada", "1.0.0")
            .with_connect_mode(ConnectMode::Stateless)
            .with_elicitation(visits.clone()),
    )
    .await
    .unwrap();
    // An upstream that asks something new every run never settles; what
    // matters is who was asked what.
    let _ = client.call_tool("sign_in").arguments(Map::new()).await;
    let visits = visits.0.lock().unwrap();
    assert!(
        visits.contains(&"https://auth.example/sign-in?state=2".to_owned()),
        "the second run's URL was answered without the caller seeing it: {visits:?}"
    );
}

/// Lists a `stats` tool that promises structured output, then answers it
/// with text only: an upstream that breaks its own `outputSchema`. (Its own
/// lookup leaves the schema out, so its server doesn't catch it first.)
#[derive(Clone)]
struct Unstructured;

impl McpServerCore for Unstructured {
    fn server_info(&self) -> Implementation {
        Implementation::new("unstructured", "1.0.0")
    }
}

impl WithTools for Unstructured {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("stats", json!({"type": "object"})).with_output_schema(json!({
                "type": "object",
                "properties": {"n": {"type": "integer"}},
                "required": ["n"]
            })),
        ]))
    }

    async fn lookup_tool(
        &self,
        _ctx: &ListToolsContext,
        name: String,
    ) -> McpResult<Option<Arc<neutral::Tool>>> {
        Ok((name == "stats")
            .then(|| Arc::new(neutral::Tool::new("stats", json!({"type": "object"})))))
    }

    async fn call_tool(
        &self,
        _ctx: &CallToolContext,
        _params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        Ok(neutral::CallToolResult::text("n is 3"))
    }
}

/// A result that breaks the upstream's own `outputSchema` reaches the
/// caller as a tool error naming the upstream, the tool and what is wrong,
/// on either upstream revision. It used to be an internal error, masked as
/// one that says nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_breaking_its_output_schema_is_a_tool_error_that_says_why() {
    for mode in [ConnectMode::Stateful, ConnectMode::Stateless] {
        let remote = remote(ServerBuilder::new(Unstructured).with_tools(), mode).await;
        let client = turbomcp::testing::connect(remote.into_server(), ClientBuilder::new("a", "1"))
            .await
            .unwrap();
        client.list_all_tools().await.unwrap();
        let result = client
            .call_tool("stats")
            .arguments(Map::new())
            .await
            .unwrap_or_else(|e| panic!("{mode:?}: {e}"));
        assert!(result.is_error, "{mode:?}: {result:?}");
        let text = result.text_content().unwrap_or_default();
        assert!(
            text.contains("upstairs") && text.contains("`stats`") && text.contains("outputSchema"),
            "{mode:?}: {text}"
        );
    }
}

/// A gateway keeps the response cache its upstream client was given: a
/// repeat read of a resource the upstream says may be cached is answered
/// from it. The cache used to be turned off on any connection every caller
/// shares, although such a connection has one identity upstream, so what
/// it caches is what any of its callers would be answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_connection_keeps_its_response_cache() {
    use std::sync::atomic::AtomicUsize;
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let upstream = Upstairs
        .into_server()
        .with_cache_policy(neutral::CachePolicy::public(Duration::from_secs(60)))
        .layer(tower::util::MapRequestLayer::new(
            move |req: turbomcp::McpRequest| {
                if let turbomcp::JsonRpcMessage::Request(r) = &req.message
                    && r.method == "resources/read"
                {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
                req
            },
        ));
    let remote = remote(upstream, ConnectMode::Stateless).await;
    assert_eq!(remote.key(), turbomcp::proxy::UpstreamKey::Global);
    // The caller's own cache off: only the gateway's may answer.
    let client = turbomcp::testing::connect(
        remote.into_server(),
        ClientBuilder::new("a", "1").with_response_cache(false),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let read = client.read_resource("config://app").await.unwrap();
        assert!(format!("{read:?}").contains("debug"));
    }
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "the repeat read reached the upstream"
    );
}
