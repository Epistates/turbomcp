//! A `subscriptions/listen` lasts as long as the connection that carries
//! it: when the connection closes, the server hears at once that the URIs
//! it watched are no longer watched.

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
