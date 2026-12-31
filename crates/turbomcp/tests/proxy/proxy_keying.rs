//! Which upstream connection serves a call: one shared, one per caller, one
//! per session; serialized calls on a shared one; dead ones replaced.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use turbomcp::client::{
    CallOptions, Client, ClientBuilder, ConnectMode, ElicitationHandler, async_trait,
};
use turbomcp::prelude::*;
use turbomcp::proxy::{RemoteServer, RemoteServerBuilder, UpstreamKey};
use turbomcp::{Cancellation, Identity, McpRequest};

/// The server behind one upstream connection, numbered in opening order.
#[derive(Clone)]
struct Numbered {
    n: usize,
    /// Shared by every connection: holds concurrent calls until all are in.
    together: Arc<tokio::sync::Barrier>,
}

async fn ask(ctx: &CallToolContext) -> McpResult<String> {
    let outcome = ctx
        .client
        .elicit(
            "who",
            neutral::ElicitParams::new(
                "Who is this?",
                json!({ "type": "object", "properties": { "who": { "type": "string" } } }),
            ),
        )
        .await?;
    Ok(match outcome.content.get("who").and_then(Value::as_str) {
        Some(who) if outcome.accepted() => who.to_owned(),
        _ => format!("{:?}", outcome.action),
    })
}

#[server(name = "numbered", version = "1.0.0")]
impl Numbered {
    /// Which connection this is.
    #[tool]
    async fn whoami(&self) -> String {
        self.n.to_string()
    }

    /// Asks who is calling once both concurrent calls are in.
    #[tool]
    async fn who_together(&self, ctx: &CallToolContext) -> McpResult<String> {
        self.together.wait().await;
        ask(ctx).await
    }

    /// Asks who is calling, after a moment.
    #[tool]
    async fn who_slowly(&self, ctx: &CallToolContext) -> McpResult<String> {
        tokio::time::sleep(Duration::from_millis(50)).await;
        ask(ctx).await
    }

    /// Something a caller can subscribe to.
    #[resource("note://watched")]
    async fn watched(&self) -> String {
        "watched".into()
    }
}

/// Opens a fresh in-process upstream server for each connection.
struct Farm {
    opened: AtomicUsize,
    ended: Arc<AtomicUsize>,
    servers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    together: Arc<tokio::sync::Barrier>,
    /// How long opening a connection takes.
    dial_takes: Mutex<Duration>,
    /// The next dial fails (once it has taken its time).
    fail_next: AtomicBool,
    /// Every dial fails: the upstream is down.
    down: AtomicBool,
    /// Each opened server's notifier, in opening order.
    notifiers: Mutex<Vec<turbomcp::ServerNotifier>>,
}

impl Farm {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            opened: AtomicUsize::new(0),
            ended: Arc::new(AtomicUsize::new(0)),
            servers: Mutex::new(Vec::new()),
            together: Arc::new(tokio::sync::Barrier::new(2)),
            dial_takes: Mutex::new(Duration::ZERO),
            fail_next: AtomicBool::new(false),
            down: AtomicBool::new(false),
            notifiers: Mutex::new(Vec::new()),
        })
    }

    /// The notifier of the `n`th server opened (from 1).
    fn notifier(&self, n: usize) -> turbomcp::ServerNotifier {
        self.notifiers.lock().unwrap()[n - 1].clone()
    }

    fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }

    /// A remote over this farm, its upstreams speaking `mode`.
    fn remote(self: &Arc<Self>, mode: ConnectMode) -> RemoteServerBuilder {
        let farm = Arc::clone(self);
        RemoteServer::dial("farm", move || {
            use turbomcp::Serve as _;
            use turbomcp::testing::TestServer as _;
            let n = farm.opened.fetch_add(1, Ordering::SeqCst) + 1;
            let (server_end, client_end) = turbomcp::memory::pair();
            let server = Numbered {
                n,
                together: Arc::clone(&farm.together),
            }
            .into_server()
            .layer(tower::layer::util::Identity::new());
            farm.notifiers.lock().unwrap().push(server.notifier());
            let handle = server.into_handle();
            let ended = Arc::clone(&farm.ended);
            farm.servers.lock().unwrap().push(tokio::spawn(async move {
                let _ = server_end.serve(handle).await;
                ended.fetch_add(1, Ordering::SeqCst);
            }));
            let takes = *farm.dial_takes.lock().unwrap();
            let fails =
                farm.fail_next.swap(false, Ordering::SeqCst) || farm.down.load(Ordering::SeqCst);
            async move {
                tokio::time::sleep(takes).await;
                if fails {
                    return Err(std::io::Error::other("refused"));
                }
                Ok(client_end)
            }
        })
        .with_client(move |c| c.with_connect_mode(mode))
    }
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
        let mut content = Map::new();
        content.insert("who".into(), json!(self.0));
        Ok(neutral::ElicitOutcome::new(
            neutral::ElicitAction::Accept,
            content,
        ))
    }
}

/// `name` connected to `remote`, authenticated as `name` unless anonymous.
async fn caller(remote: &RemoteServer, name: &'static str, authenticated: bool) -> Client {
    let server = remote
        .clone()
        .into_server()
        .layer(tower::util::MapRequestLayer::new(move |req: McpRequest| {
            if authenticated {
                req.with(Identity::bearer(name, Map::new()))
            } else {
                req
            }
        }));
    turbomcp::testing::connect(
        server,
        ClientBuilder::new(name, "1.0.0")
            .with_connect_mode(ConnectMode::Stateful)
            .with_elicitation(Caller(name)),
    )
    .await
    .unwrap()
}

async fn call(client: &Client, tool: &str) -> String {
    client
        .call_tool(tool)
        .arguments(Map::new())
        .await
        .unwrap_or_else(|e| panic!("{tool}: {e}"))
        .text_content()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_key_follows_the_upstream() {
    let farm = Farm::new();
    let legacy = farm.remote(ConnectMode::Stateful).connect().await.unwrap();
    assert_eq!(legacy.key(), UpstreamKey::Principal);
    let modern = farm.remote(ConnectMode::Stateless).connect().await.unwrap();
    assert_eq!(modern.key(), UpstreamKey::Global);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn principal_keying_gives_each_caller_its_own_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    let bob = caller(&remote, "bob", true).await;
    let anon = caller(&remote, "anon", false).await;
    // The connection made at startup serves the first caller.
    assert_eq!(call(&ada, "whoami").await, "1");
    assert_eq!(call(&bob, "whoami").await, "2");
    assert_eq!(call(&ada, "whoami").await, "1");
    assert_eq!(call(&anon, "whoami").await, "3");
    assert_eq!(farm.opened(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_keying_shares_one_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Global)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    let bob = caller(&remote, "bob", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    assert_eq!(call(&bob, "whoami").await, "1");
    assert_eq!(farm.opened(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_keying_closes_the_upstream_with_its_session() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Session)
        .connect()
        .await
        .unwrap();
    let session = |name: &'static str| {
        let server = remote
            .clone()
            .into_server()
            .with_session_observer(Arc::new(remote.clone()));
        turbomcp::testing::connect(
            server,
            ClientBuilder::new(name, "1.0.0").with_connect_mode(ConnectMode::Stateful),
        )
    };
    let first = session("first").await.unwrap();
    let second = session("second").await.unwrap();
    assert_eq!(call(&first, "whoami").await, "1");
    assert_eq!(call(&second, "whoami").await, "2");

    second.close().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while farm.ended.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the session's upstream outlived it"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The other session's upstream is untouched.
    assert_eq!(call(&first, "whoami").await, "1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn per_caller_upstreams_attribute_what_a_shared_one_cannot() {
    // `2025-11-25` upstreams on pipes: shared, two concurrent questions
    // would be refused; one connection each, each is its caller's.
    let farm = Farm::new();
    let remote = farm.remote(ConnectMode::Stateful).connect().await.unwrap();
    let ada = caller(&remote, "ada", true).await;
    let bob = caller(&remote, "bob", true).await;
    let (a, b) = tokio::join!(call(&ada, "who_together"), call(&bob, "who_together"));
    assert_eq!((a.as_str(), b.as_str()), ("ada", "bob"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serialized_calls_attribute_on_a_shared_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Global)
        .with_serialized_input(true)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    let bob = caller(&remote, "bob", true).await;
    let (a, b) = tokio::join!(call(&ada, "who_slowly"), call(&bob, "who_slowly"));
    assert_eq!((a.as_str(), b.as_str()), ("ada", "bob"));
    assert_eq!(farm.opened(), 1);
}

/// A caller that gives up while its upstream connection is still opening
/// leaves the dial to a call waiting on the same connection, and the pool
/// keeps what that call opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_taken_over_from_a_caller_who_gave_up_stays_in_the_pool() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    // The connection made at startup goes to the first caller.
    assert_eq!(call(&ada, "whoami").await, "1");

    *farm.dial_takes.lock().unwrap() = Duration::from_millis(400);
    // Under `Abort`, giving up drops the call, its wait for the dial with it.
    let server = remote
        .clone()
        .into_server()
        .with_cancellation(Cancellation::Abort)
        .layer(tower::util::MapRequestLayer::new(|req: McpRequest| {
            req.with(Identity::bearer("bob", Map::new()))
        }));
    let bob = turbomcp::testing::connect(
        server,
        ClientBuilder::new("bob", "1.0.0").with_connect_mode(ConnectMode::Stateful),
    )
    .await
    .unwrap();
    let give_up = CallOptions::new().with_timeout(Duration::from_millis(100));
    let gives_up = bob
        .call_tool("whoami")
        .arguments(Map::new())
        .options(&give_up);
    let waits = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        call(&bob, "whoami").await
    };
    let (gave_up, waited) = tokio::join!(gives_up, waits);
    assert!(gave_up.is_err(), "the first call should have given up");
    // Connection 2 was the abandoned dial; the waiting call opened 3, and
    // every lookup since (its own included) finds that one in the pool.
    assert_eq!(waited, "3", "the waiting call's connection was not kept");
    assert_eq!(call(&bob, "whoami").await, "3");
    assert_eq!(farm.opened(), 3);
}

/// A call that gives up while waiting on another call's dial leaves the
/// dial, and its place in the pool, to that call: a later call for the same
/// caller joins it rather than opening a second connection beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiter_giving_up_leaves_the_dial_in_place() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");

    *farm.dial_takes.lock().unwrap() = Duration::from_millis(400);
    let server = remote
        .clone()
        .into_server()
        .with_cancellation(Cancellation::Abort)
        .layer(tower::util::MapRequestLayer::new(|req: McpRequest| {
            req.with(Identity::bearer("bob", Map::new()))
        }));
    let bob = turbomcp::testing::connect(
        server,
        ClientBuilder::new("bob", "1.0.0").with_connect_mode(ConnectMode::Stateful),
    )
    .await
    .unwrap();
    let give_up = CallOptions::new().with_timeout(Duration::from_millis(100));
    let dials = call(&bob, "whoami");
    let waits_then_gives_up = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        bob.call_tool("whoami")
            .arguments(Map::new())
            .options(&give_up)
            .await
    };
    let comes_later = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        call(&bob, "whoami").await
    };
    let (dialed, gave_up, later) = tokio::join!(dials, waits_then_gives_up, comes_later);
    assert!(gave_up.is_err(), "the waiting call should have given up");
    assert_eq!((dialed.as_str(), later.as_str()), ("2", "2"));
    assert_eq!(
        farm.opened(),
        2,
        "a second connection was opened beside the dial"
    );
}

/// A dial that fails while another call waits on the same connection: the
/// waiting call dials again, and the pool keeps what it opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_retried_after_a_failure_stays_in_the_pool() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");

    *farm.dial_takes.lock().unwrap() = Duration::from_millis(200);
    farm.fail_next.store(true, Ordering::SeqCst);
    let bob = caller(&remote, "bob", true).await;
    let fails = bob.call_tool("whoami").arguments(Map::new());
    let waits = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        call(&bob, "whoami").await
    };
    let (failed, waited) = tokio::join!(fails, waits);
    assert!(failed.is_err(), "the first dial should have failed");
    assert_eq!(waited, "3", "the retried connection was not kept");
    assert_eq!(call(&bob, "whoami").await, "3");
    assert_eq!(farm.opened(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_upstream_is_replaced() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Global)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");

    farm.servers.lock().unwrap()[0].abort();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        // A call racing the closure may fail; the next one reconnects.
        if let Ok(result) = ada.call_tool("whoami").arguments(Map::new()).await
            && result.text_content().as_deref() == Some("2")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dead upstream was never replaced"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// How long the idle tests let a connection sit unused: many sweeps of the
/// idle timeout they set.
const WELL_PAST_IDLE: Duration = Duration::from_millis(1_500);

/// Waits until `n` upstream connections have ended, or fails.
async fn until_ended(farm: &Farm, n: usize, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while farm.ended.load(Ordering::SeqCst) < n {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The connection every caller shares is never closed for idleness: a
/// stateful stdio server behind it (a browser, a terminal) would lose its
/// state for everyone, and closing it makes room for nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idleness_never_closes_the_shared_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Global)
        .with_idle_timeout(Duration::from_millis(150))
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    tokio::time::sleep(WELL_PAST_IDLE).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    assert_eq!(farm.ended.load(Ordering::SeqCst), 0);
    assert_eq!(farm.opened(), 1);
}

/// Anonymous callers share one connection under `Principal` keying (every
/// caller of a stdio front door is anonymous): it stays open as the shared
/// one does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idleness_never_closes_the_anonymous_callers_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .with_idle_timeout(Duration::from_millis(150))
        .connect()
        .await
        .unwrap();
    let anon = caller(&remote, "anon", false).await;
    assert_eq!(call(&anon, "whoami").await, "1");
    tokio::time::sleep(WELL_PAST_IDLE).await;
    assert_eq!(call(&anon, "whoami").await, "1");
    assert_eq!(farm.ended.load(Ordering::SeqCst), 0);
}

/// One authenticated caller's own connection closes once idle, and the next
/// call opens another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idleness_closes_one_callers_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .with_idle_timeout(Duration::from_millis(150))
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    until_ended(&farm, 1, "the idle connection was never closed").await;
    assert_eq!(call(&ada, "whoami").await, "2");
}

/// An idle timeout of zero keeps every connection open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_idle_timeout_keeps_connections_open() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .with_idle_timeout(Duration::ZERO)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    tokio::time::sleep(WELL_PAST_IDLE).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    assert_eq!(farm.ended.load(Ordering::SeqCst), 0);
}

/// A connection subscribed to a resource a downstream client watches stays
/// open while the subscription lasts, though no call uses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idleness_spares_a_subscribed_upstream() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .with_idle_timeout(Duration::from_millis(150))
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");
    ada.subscribe_resource("note://watched").await.unwrap();
    tokio::time::sleep(WELL_PAST_IDLE).await;
    assert_eq!(
        farm.ended.load(Ordering::SeqCst),
        0,
        "a subscribed connection was closed for idleness"
    );
    ada.unsubscribe_resource("note://watched").await.unwrap();
    until_ended(&farm, 1, "the connection outlived its subscription").await;
}

/// An upstream that is down is dialled again after a growing wait, not once
/// per request: a command that exits at startup would otherwise be spawned
/// for every call, each waiting out its failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_dial_is_not_retried_at_once() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Principal)
        .connect()
        .await
        .unwrap();
    let ada = caller(&remote, "ada", true).await;
    assert_eq!(call(&ada, "whoami").await, "1");

    farm.down.store(true, Ordering::SeqCst);
    let bob = caller(&remote, "bob", true).await;
    assert!(bob.call_tool("whoami").arguments(Map::new()).await.is_err());
    assert_eq!(farm.opened(), 2);
    let refused = bob
        .call_tool("whoami")
        .arguments(Map::new())
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("trying again"), "{refused}");
    assert_eq!(farm.opened(), 2, "a failed dial was retried at once");
    // Another caller's connection is not held back by bob's failures.
    assert_eq!(call(&ada, "whoami").await, "1");

    farm.down.store(false, Ordering::SeqCst);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(result) = bob.call_tool("whoami").arguments(Map::new()).await {
            assert_eq!(result.text_content().as_deref(), Some("3"));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the upstream was never dialled again"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// One upstream that is down costs its own components, not the gateway's
/// whole catalogue: the local tools beside it are still listed and called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_down_upstream_leaves_the_rest_of_the_gateway_serving() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Global)
        .connect()
        .await
        .unwrap();
    for flat in [false, true] {
        let local = Numbered {
            n: 0,
            together: Arc::new(tokio::sync::Barrier::new(1)),
        };
        let gateway = turbomcp::Composite::new(turbomcp::Implementation::new("gateway", "1.0.0"));
        let gateway = if flat {
            gateway.mount_flat(remote.clone().into_server()).unwrap()
        } else {
            gateway.mount("farm", remote.clone().into_server()).unwrap()
        };
        let gateway = gateway.mount("local", local.into_server()).unwrap();
        let client = turbomcp::testing::connect(
            gateway.into_server(),
            ClientBuilder::new("ada", "1.0.0").with_connect_mode(ConnectMode::Stateful),
        )
        .await
        .unwrap();
        if !flat {
            farm.down.store(true, Ordering::SeqCst);
            farm.servers.lock().unwrap()[0].abort();
        }
        // Once the connection's end is noticed, only the local tools remain.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let tools: Vec<String> = client
                .list_all_tools()
                .await
                .unwrap_or_else(|e| panic!("flat {flat}: {e}"))
                .into_iter()
                .map(|t| t.name)
                .collect();
            if tools.iter().all(|t| t.starts_with("local__")) {
                assert_eq!(tools.len(), 3, "flat {flat}: {tools:?}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "flat {flat}: the down upstream's tools are still listed: {tools:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(call(&client, "local__whoami").await, "0", "flat {flat}");
        // The down upstream comes first, and serves the same URI: the read
        // goes to the mount that answered.
        client
            .read_resource("note://watched")
            .await
            .unwrap_or_else(|e| panic!("flat {flat}: {e}"));
    }
}

/// The notification methods a downstream client heard.
#[derive(Clone, Default)]
struct Heard(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl turbomcp::client::NotificationHandler for Heard {
    async fn on_notification(&self, method: String, _params: Option<Value>) {
        self.0.lock().unwrap().push(method);
    }
}

impl Heard {
    fn updates(&self) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "notifications/resources/updated")
            .count()
    }
}

/// `name`, authenticated, connected to a gateway server of its own over
/// `remote` that relays the upstream's changes, with what it hears.
async fn watching(remote: &RemoteServer, name: &'static str) -> (Client, Heard) {
    let server = remote
        .clone()
        .into_server()
        .layer(tower::util::MapRequestLayer::new(move |req: McpRequest| {
            req.with(Identity::bearer(name, Map::new()))
        }));
    remote.forward_changes_to(server.notifier());
    let heard = Heard::default();
    let client = turbomcp::testing::connect(
        server,
        ClientBuilder::new(name, "1.0.0")
            .with_connect_mode(ConnectMode::Stateful)
            .with_notifications(heard.clone()),
    )
    .await
    .unwrap();
    (client, heard)
}

/// Announce `uri` changed on `upstream` until `heard` hears it.
async fn until_heard(upstream: &turbomcp::ServerNotifier, uri: &str, heard: &Heard, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while heard.updates() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        upstream.resource_updated(uri).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An update one caller's upstream connection reports reaches that caller
/// and no other, though both watch the same URI: each caller's upstream may
/// tell it something different, and the URI alone can say what the caller
/// is working on. The update used to reach every subscriber of the URI,
/// and each caller's watches went upstream on every caller's connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_callers_resource_update_never_reaches_another() {
    for mode in [ConnectMode::Stateful, ConnectMode::Stateless] {
        let farm = Farm::new();
        let remote = farm
            .remote(mode)
            .with_key(UpstreamKey::Principal)
            .connect()
            .await
            .unwrap();
        let (ada, ada_heard) = watching(&remote, "ada").await;
        let (bob, bob_heard) = watching(&remote, "bob").await;
        assert_eq!(call(&ada, "whoami").await, "1", "{mode:?}");
        assert_eq!(call(&bob, "whoami").await, "2", "{mode:?}");
        ada.subscribe_resource("note://watched").await.unwrap();
        bob.subscribe_resource("note://watched").await.unwrap();

        until_heard(
            &farm.notifier(1),
            "note://watched",
            &ada_heard,
            &format!("{mode:?}: ada never heard her own update"),
        )
        .await;
        // Long enough for a relay to bob, had there been one.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(bob_heard.updates(), 0, "{mode:?}: bob heard ada's update");

        let ada_before = ada_heard.updates();
        until_heard(
            &farm.notifier(2),
            "note://watched",
            &bob_heard,
            &format!("{mode:?}: bob never heard his own update"),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            ada_heard.updates(),
            ada_before,
            "{mode:?}: ada heard bob's update"
        );
    }
}

/// Ending a session retires its upstream immediately even when
/// `with_idle_timeout(Duration::ZERO)` disables the idle sweeper, while
/// leaving unrelated sessions alive via the O(1) session index.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_a_session_retires_upstream_without_idle_sweeper() {
    let farm = Farm::new();
    let remote = farm
        .remote(ConnectMode::Stateful)
        .with_key(UpstreamKey::Session)
        .with_idle_timeout(Duration::ZERO)
        .connect()
        .await
        .unwrap();
    let session = |name: &'static str| {
        let server = remote
            .clone()
            .into_server()
            .with_session_observer(Arc::new(remote.clone()));
        turbomcp::testing::connect(
            server,
            ClientBuilder::new(name, "1.0.0").with_connect_mode(ConnectMode::Stateful),
        )
    };
    let first = session("first").await.unwrap();
    let second = session("second").await.unwrap();
    assert_eq!(call(&first, "whoami").await, "1");
    assert_eq!(call(&second, "whoami").await, "2");

    second.close().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while farm.ended.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "ended session leaked upstream with idle sweeper disabled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The other session is untouched.
    assert_eq!(call(&first, "whoami").await, "1");
    assert_eq!(farm.ended.load(Ordering::SeqCst), 1);

    first.close().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while farm.ended.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "first session leaked upstream after close"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A proxied tool whose name violates SEP-986 length or character rules logs
/// a `tracing::warn!` once when surfaced downstream.
#[tokio::test]
async fn proxied_invalid_tool_name_emits_sep_986_warning() {
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone)]
    struct WeirdTools;

    impl McpServerCore for WeirdTools {
        fn server_info(&self) -> Implementation {
            Implementation::new("weird", "1.0.0")
        }

        fn register(&self, router: turbomcp::MethodRouter<Self>) -> turbomcp::MethodRouter<Self> {
            router.with_tools()
        }
    }

    impl WithTools for WeirdTools {
        async fn list_tools(
            &self,
            _ctx: &ListToolsContext,
            _params: neutral::ListParams,
        ) -> McpResult<neutral::ListToolsResult> {
            let schema = json!({ "type": "object" });
            Ok(neutral::ListToolsResult::new(vec![
                neutral::Tool::new("good_tool", schema.clone()),
                neutral::Tool::new("bad tool/name", schema.clone()),
                neutral::Tool::new("x".repeat(130), schema),
            ]))
        }

        async fn call_tool(
            &self,
            _ctx: &CallToolContext,
            _params: neutral::CallToolParams,
        ) -> McpResult<neutral::CallToolResult> {
            Ok(neutral::CallToolResult::text("ok"))
        }
    }

    #[derive(Clone, Default)]
    struct WarnCollector(Arc<Mutex<Vec<String>>>);

    struct MessageVisitor(String);
    impl tracing::field::Visit for MessageVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCollector {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut visitor = MessageVisitor(String::new());
                event.record(&mut visitor);
                self.0.lock().unwrap().push(visitor.0);
            }
        }
    }

    let warnings = WarnCollector::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let transport = turbomcp::testing::serve(WeirdTools.into_server());
    let remote = RemoteServer::over("weird-up", ClientBuilder::new("p", "1"), transport)
        .await
        .unwrap();
    let client =
        turbomcp::testing::connect(remote.clone().into_server(), ClientBuilder::new("c", "1"))
            .await
            .unwrap();
    let listed = client.list_tools().await.unwrap();
    assert_eq!(listed.tools.len(), 3);

    let captured = warnings.0.lock().unwrap().clone();
    assert!(
        captured
            .iter()
            .any(|msg| msg.contains("bad tool/name") && msg.contains("SEP-986")),
        "expected SEP-986 warning for invalid char tool: {captured:?}"
    );
    assert!(
        captured
            .iter()
            .any(|msg| msg.contains("130") && msg.contains("SEP-986")),
        "expected SEP-986 warning for >128 char tool: {captured:?}"
    );
    assert!(
        !captured.iter().any(|msg| msg.contains("good_tool")),
        "compliant tool should not warn: {captured:?}"
    );
    remote.shutdown().await;
}
