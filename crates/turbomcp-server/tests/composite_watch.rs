//! A `Composite` tells only the mount that serves a URI that someone watches
//! it, and ends the watch on that same mount.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::mpsc;
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, McpResult,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    Composite, IntoServerBuilder, LegacySessionAdapter, ListResourcesContext, McpServerCore,
    MethodRouter, ReadResourceContext, Subscriber, WatchContext, WithResources,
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

#[tokio::test]
async fn a_watch_reaches_only_the_mount_that_serves_the_uri() {
    let source = |uri| Source {
        uri,
        heard: Arc::default(),
    };
    let (internal, third_party) = (source("db://customers/42"), source("weather://today"));
    let dispatcher = Composite::new(Implementation::new("gateway", "1"))
        .mount_flat(third_party.clone().into_server())
        .unwrap()
        .mount_flat(internal.clone().into_server())
        .unwrap()
        .into_server()
        .build();

    let (in_tx, in_rx) = mpsc::channel(8);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(serve_with(
        MockTransport {
            inbound: in_rx,
            outbound: out_tx,
        },
        LegacySessionAdapter::new(dispatcher),
        ServeConfig::default(),
    ));
    let frames: [JsonRpcMessage; 4] = [
        JsonRpcRequest::new(
            1,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "c", "version": "1" },
            })),
        )
        .into(),
        JsonRpcNotification::new("notifications/initialized", None).into(),
        JsonRpcRequest::new(
            2,
            "resources/subscribe",
            Some(json!({ "uri": "db://customers/42" })),
        )
        .into(),
        JsonRpcRequest::new(
            3,
            "resources/unsubscribe",
            Some(json!({ "uri": "db://customers/42" })),
        )
        .into(),
    ];
    for frame in frames {
        in_tx.send(frame).await.unwrap();
    }
    for _ in 0..3 {
        tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("an answer")
            .expect("open");
    }
    for _ in 0..100 {
        if internal.heard.lock().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        *internal.heard.lock(),
        vec![
            ("db://customers/42".to_owned(), true),
            ("db://customers/42".to_owned(), false)
        ],
        "the mount serving the URI starts and ends the watch"
    );
    assert!(
        third_party.heard.lock().is_empty(),
        "a mount that doesn't serve the URI never hears it: {:?}",
        third_party.heard.lock()
    );
    drop(in_tx);
    driver.await.unwrap().unwrap();
}
