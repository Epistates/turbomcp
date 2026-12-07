//! What a [`RequestObserver`] sees beyond the requests a client sends: the
//! notifications it sends, each ended once written and carrying the
//! observer's `_meta`, and the requests and notifications the server sends
//! it, each ended with the client's answer, or once its handlers have had it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, split};
use turbomcp_client::{
    ClientBuilder, ClientError, ConnectMode, HandlerContext, InboundRequest, InboundScope,
    NotificationHandler, OutboundRequest, RequestObserver, RequestScope, SamplingHandler,
};
use turbomcp_core::JsonRpcError;
use turbomcp_core::codec::SerdeJsonCodec;
use turbomcp_protocol::neutral;
use turbomcp_service::io::LineTransport;

/// What happened, in order.
type Events = Arc<Mutex<Vec<String>>>;

fn note(events: &Events, event: String) {
    events.lock().unwrap().push(event);
}

/// Records each message it sees start and end.
struct Recorder(Events);

impl RequestObserver for Recorder {
    fn start(&self, request: &OutboundRequest<'_>) -> Box<dyn RequestScope> {
        let what = format!(
            "{} {}",
            if request.id.is_some() {
                "request"
            } else {
                "notification"
            },
            request.method
        );
        note(&self.0, format!("sent {what}"));
        Box::new(Ended(self.0.clone(), what))
    }

    fn receive(&self, request: &InboundRequest<'_>) -> Box<dyn InboundScope> {
        let what = format!(
            "{} {}",
            if request.id.is_some() {
                "request"
            } else {
                "notification"
            },
            request.method
        );
        note(&self.0, format!("received {what}"));
        Box::new(Ended(self.0.clone(), what))
    }
}

struct Ended(Events, String);

impl RequestScope for Ended {
    fn meta(&self) -> Map<String, Value> {
        let mut meta = Map::new();
        meta.insert("observed".into(), json!(true));
        meta
    }

    fn finish(self: Box<Self>, outcome: Result<&Value, &ClientError>) {
        let how = match outcome {
            Ok(_) => "ok".to_owned(),
            Err(error) => error.to_string(),
        };
        note(&self.0, format!("ended {} {how}", self.1));
    }
}

impl InboundScope for Ended {
    fn finish(self: Box<Self>, outcome: Result<&Value, &JsonRpcError>) {
        let how = match outcome {
            Ok(_) => "ok".to_owned(),
            Err(error) => error.code.to_string(),
        };
        note(&self.0, format!("answered {} {how}", self.1));
    }
}

/// Answers sampling, and hears notifications, saying so.
struct Handlers(Events);

#[async_trait]
impl SamplingHandler for Handlers {
    async fn create_message(
        &self,
        _ctx: &HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> turbomcp_client::ClientResult<neutral::CreateMessageResult> {
        note(&self.0, "handled sampling/createMessage".into());
        Ok(neutral::CreateMessageResult::text("model", "ok"))
    }
}

#[async_trait]
impl NotificationHandler for Handlers {
    async fn on_notification(&self, method: String, _params: Option<Value>) {
        note(&self.0, format!("handled {method}"));
    }
}

fn result_for(frame: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": frame["id"], "result": result })
}

#[tokio::test]
async fn the_observer_sees_notifications_and_what_the_server_sends() {
    let events = Events::default();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let wire = Arc::new(Mutex::new(Vec::<Value>::new()));
    let written = Arc::clone(&wire);
    tokio::spawn(async move {
        let (rd, mut wr) = split(server_io);
        let mut lines = BufReader::new(rd).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&line).unwrap();
            written.lock().unwrap().push(frame.clone());
            let out = match frame.get("method").and_then(Value::as_str) {
                Some("initialize") => vec![result_for(
                    &frame,
                    json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": { "name": "scripted", "version": "1.0.0" }
                    }),
                )],
                Some("notifications/initialized") => vec![
                    json!({ "jsonrpc": "2.0", "id": "s1", "method": "sampling/createMessage",
                        "params": { "messages": [{ "role": "user",
                            "content": { "type": "text", "text": "hi" } }], "maxTokens": 5 } }),
                    json!({ "jsonrpc": "2.0", "id": "s2", "method": "roots/list" }),
                    json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }),
                ],
                _ => Vec::new(),
            };
            for out in out {
                wr.write_all(format!("{out}\n").as_bytes()).await.unwrap();
            }
        }
    });
    let (rd, wr) = split(client_io);
    let client = ClientBuilder::new("observed", "1.0.0")
        .with_connect_mode(ConnectMode::Stateful)
        .with_sampling(Handlers(events.clone()))
        .with_notifications(Handlers(events.clone()))
        .with_observer(Arc::new(Recorder(events.clone())))
        .connect(LineTransport::new(BufReader::new(rd), wr, SerdeJsonCodec))
        .await
        .expect("handshake");

    let expected = [
        "sent request initialize",
        "ended request initialize ok",
        "sent notification notifications/initialized",
        "ended notification notifications/initialized ok",
        "received request sampling/createMessage",
        "handled sampling/createMessage",
        "answered request sampling/createMessage ok",
        // No roots handler: the client says the method isn't there.
        "received request roots/list",
        "answered request roots/list -32601",
        "received notification notifications/tools/list_changed",
        "handled notifications/tools/list_changed",
        "answered notification notifications/tools/list_changed ok",
    ];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let seen = events.lock().unwrap().clone();
        let done = expected.iter().all(|e| seen.iter().any(|s| s == e));
        if done {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{seen:#?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen = events.lock().unwrap().clone();
    // Each ends after it starts, and a server's message after its handler.
    let at = |event: &str| seen.iter().position(|s| s == event).unwrap();
    for pair in [
        (
            "sent notification notifications/initialized",
            "ended notification notifications/initialized ok",
        ),
        (
            "received request sampling/createMessage",
            "handled sampling/createMessage",
        ),
        (
            "handled sampling/createMessage",
            "answered request sampling/createMessage ok",
        ),
        (
            "handled notifications/tools/list_changed",
            "answered notification notifications/tools/list_changed ok",
        ),
    ] {
        assert!(at(pair.0) < at(pair.1), "{pair:?} in {seen:#?}");
    }

    // The observer's `_meta` rides the notification, as it does a request.
    let initialized = wire
        .lock()
        .unwrap()
        .iter()
        .find(|f| f["method"] == "notifications/initialized")
        .cloned()
        .expect("initialized on the wire");
    assert_eq!(initialized["params"]["_meta"]["observed"], true);
    drop(client);
}
