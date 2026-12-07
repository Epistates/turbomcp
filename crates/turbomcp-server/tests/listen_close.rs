//! A `subscriptions/listen` lasts as long as the connection that carries
//! it: when the connection closes, the server hears at once that the URIs
//! it watched are no longer watched, and shutting one connection down
//! closes that connection's listens alone.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::mpsc;
use turbomcp_core::{Implementation, JsonRpcMessage, JsonRpcRequest, McpResult};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    IntoServerBuilder, ListResourcesContext, McpServerCore, MethodRouter, ReadResourceContext,
    Subscriber, WatchContext, WithResources,
};
use turbomcp_service::{CancellationToken, Pipe, ServeConfig, Transport, serve_with};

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

/// Serves one URI, and records every watch it hears.
#[derive(Clone)]
struct Source {
    uri: &'static str,
    heard: Arc<Mutex<Vec<(String, bool)>>>,
}

impl McpServerCore for Source {
    fn server_info(&self) -> Implementation {
        Implementation::new(self.uri, "1")
    }

    fn register(&self, router: MethodRouter<Self>) -> MethodRouter<Self> {
        router.with_resources()
    }
}

impl WithResources for Source {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![
            neutral::Resource::new(self.uri, self.uri),
        ]))
    }

    async fn read_resource(
        &self,
        _ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        Ok(neutral::ReadResourceResult::text(params.uri, "x"))
    }

    async fn watch_resource(&self, _ctx: &WatchContext, uri: String) {
        self.heard.lock().push((uri, true));
    }

    async fn unwatch_resource(&self, _subscriber: &Subscriber, uri: String) {
        self.heard.lock().push((uri, false));
    }
}

/// A server whose data rarely changes never publishes, and nothing else
/// subscribes, so the watch a closed listen left used to stay until one of
/// those happened: for a gateway, an upstream subscription kept open with
/// nobody listening.
#[tokio::test]
async fn a_closed_connection_ends_its_listens_watches() {
    let source = Source {
        uri: "db://customers/42",
        heard: Arc::default(),
    };
    let dispatcher = source.clone().into_server().build();
    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport {
            inbound: in_rx,
            outbound: out_tx,
        },
        dispatcher,
        ServeConfig::default(),
    ));
    in_tx
        .send(
            JsonRpcRequest::new(
                1,
                "subscriptions/listen",
                Some(json!({
                    "notifications": { "resourceSubscriptions": ["db://customers/42"] },
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                    },
                })),
            )
            .into(),
        )
        .await
        .unwrap();
    let ack = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("an acknowledgement")
        .expect("open");
    assert!(
        matches!(&ack, JsonRpcMessage::Notification(n)
            if n.method == "notifications/subscriptions/acknowledged"),
        "{ack:?}"
    );
    let heard = |n: usize| {
        let heard = Arc::clone(&source.heard);
        async move {
            for _ in 0..200 {
                if heard.lock().len() >= n {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            heard.lock().clone()
        }
    };
    assert_eq!(heard(1).await, vec![("db://customers/42".to_owned(), true)]);

    // The client goes away.
    drop(in_tx);
    driver.await.unwrap().unwrap();
    assert_eq!(
        heard(2).await,
        vec![
            ("db://customers/42".to_owned(), true),
            ("db://customers/42".to_owned(), false)
        ],
        "the server hears the watch end when its connection closes"
    );
}

/// One client of a server served over many connections, each a `Pipe`
/// with its own shutdown token: `(to the server, from the server)`.
struct Client {
    to: mpsc::Sender<JsonRpcMessage>,
    from: mpsc::UnboundedReceiver<JsonRpcMessage>,
}

impl Client {
    async fn listen(&mut self, uri: &str) {
        self.to
            .send(
                JsonRpcRequest::new(
                    1,
                    "subscriptions/listen",
                    Some(json!({
                        "notifications": { "resourceSubscriptions": [uri] },
                        "_meta": {
                            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                            "io.modelcontextprotocol/clientCapabilities": {},
                        },
                    })),
                )
                .into(),
            )
            .await
            .unwrap();
        let ack = self.next().await.expect("an acknowledgement");
        assert!(
            matches!(&ack, JsonRpcMessage::Notification(n)
                if n.method == "notifications/subscriptions/acknowledged"),
            "{ack:?}"
        );
    }

    async fn next(&mut self) -> Option<JsonRpcMessage> {
        tokio::time::timeout(Duration::from_millis(500), self.from.recv())
            .await
            .ok()
            .flatten()
    }
}

/// An accept loop that gives each connection its own shutdown token, to
/// disconnect one client, used to close every connection's listens: each
/// client got the closing response, and its subscription was gone.
#[tokio::test]
async fn shutting_one_connection_down_closes_its_listens_alone() {
    let source = Source {
        uri: "db://customers/42",
        heard: Arc::default(),
    };
    let server = source.clone().into_server().into_runtime();
    let notifier = server.notifier();
    let connect = |shutdown: CancellationToken| {
        let (to, inbound) = mpsc::channel(8);
        let (outbound, from) = mpsc::unbounded_channel();
        let pipe = Pipe::new(MockTransport { inbound, outbound })
            .with_config(ServeConfig::default().with_shutdown(shutdown));
        let serving = tokio::spawn(server.clone().serve(pipe));
        (Client { to, from }, serving)
    };
    let (kicked_token, kept_token) = (CancellationToken::new(), CancellationToken::new());
    let (mut kicked, kicked_serving) = connect(kicked_token.clone());
    let (mut kept, _kept_serving) = connect(kept_token);
    kicked.listen("db://customers/42").await;
    kept.listen("db://customers/42").await;

    kicked_token.cancel();
    let closing = kicked.next().await.expect("the closing response");
    assert!(
        matches!(&closing, JsonRpcMessage::Response(r) if r.result.as_ref()
            .is_some_and(|v| v["resultType"] == "complete")),
        "{closing:?}"
    );
    kicked_serving.await.unwrap().unwrap();
    assert!(
        kept.next().await.is_none(),
        "the other connection's listen is left alone"
    );

    notifier.resource_updated("db://customers/42").await;
    let update = kept.next().await.expect("the update");
    assert!(
        matches!(&update, JsonRpcMessage::Notification(n)
            if n.method == "notifications/resources/updated"),
        "{update:?}"
    );
}
