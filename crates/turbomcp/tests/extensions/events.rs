//! Events end-to-end through the real client: discovery, poll cursors and
//! push delivery over the in-memory transport.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use turbomcp::client::{Client, ClientBuilder, ConnectMode, SubscriptionEvent};
use turbomcp::events::{
    self, EventHooks, EventOccurrence, EventStreamItem, EventType, EventsClient, EventsExtension,
    HooksOnly, PollParams, StreamParams, SubscriptionContext,
};
use turbomcp::prelude::*;

#[derive(Debug)]
struct FailingHooks;

#[async_trait]
impl EventHooks for FailingHooks {
    async fn transform(
        &self,
        _subscription: &SubscriptionContext,
        event: &EventOccurrence,
    ) -> Result<Option<EventOccurrence>, McpError> {
        if event.data.get("fail").and_then(|value| value.as_bool()) == Some(true) {
            return Err(McpError::internal("transient transform failure"));
        }
        Ok(Some(event.clone()))
    }
}

#[derive(Clone)]
struct Empty;

impl McpServerCore for Empty {
    fn server_info(&self) -> Implementation {
        Implementation::new("events-test", "1.0.0")
    }
}

fn event_type() -> EventType {
    EventType::new(
        "deploys",
        "Deployment finished",
        json!({"type": "object"}),
        json!({"type": "object"}),
    )
}

fn extension() -> EventsExtension {
    EventsExtension::builder()
        .event(event_type())
        .build()
        .unwrap()
}

async fn connect(extension: EventsExtension) -> (Client, EventsClient) {
    let events = EventsClient::new();
    let builder = events.install(
        ClientBuilder::new("events-client", "1.0.0").with_connect_mode(ConnectMode::Stateless),
    );
    let client = super::checked_connect(
        Empty.into_server().with_extension(Arc::new(extension)),
        builder,
    )
    .await
    .expect("handshake");
    (client, events)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_lists_event_types() {
    let (client, events) = connect(extension()).await;
    let caps = client.server_capabilities();
    assert!(
        caps.extensions.contains_key(events::EXTENSION_ID),
        "{caps:?}"
    );

    let types = events.list_all_events(&client).await.expect("events/list");
    assert_eq!(types.len(), 1);
    assert_eq!(types[0].name, "deploys");
    assert!(types[0].supports(events::DeliveryMode::Poll));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_changed_notifications_invalidate_and_refresh_the_catalog() {
    let extension = EventsExtension::builder()
        .event(event_type())
        .with_list_changed(true)
        .build()
        .unwrap();
    let (client, events) = connect(extension.clone()).await;
    let mut subscription = events
        .listen_list_changed(&client)
        .await
        .expect("listen for events list changes");
    assert_eq!(
        subscription.accepted().extension_notifications["eventsListChanged"],
        json!(true)
    );
    let mut generation = events.list_changed();
    let types = events.list_all_events(&client).await.unwrap();
    assert_eq!(types[0].description, "Deployment finished");

    // The server activates extension listeners just after queueing the
    // acknowledgement, so retry until an update lands after activation.
    let mut updated = event_type();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut attempt = 0;
    loop {
        attempt += 1;
        updated.description = format!("Deployment finished (updated {attempt})");
        extension.upsert_event(updated.clone()).await.unwrap();
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "list_changed generation was not announced"
        );
        match tokio::time::timeout(
            remaining.min(Duration::from_millis(250)),
            generation.changed(),
        )
        .await
        {
            Ok(Ok(())) => break,
            Ok(Err(error)) => panic!("list_changed channel closed: {error}"),
            Err(_) => {}
        }
    }
    assert!(*generation.borrow() >= 1);
    let mut announced = false;
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_secs(2), subscription.next())
            .await
            .unwrap()
        {
            Some(SubscriptionEvent::Other { method, .. })
                if method == "notifications/events/list_changed" =>
            {
                announced = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(
        announced,
        "the subscription receives the extension notification"
    );

    let types = events.list_all_events(&client).await.unwrap();
    assert_eq!(types[0].description, updated.description);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_bootstraps_then_resumes_from_the_cursor() {
    let extension = extension();
    let (client, events) = connect(extension.clone()).await;

    let first = events
        .poll(
            &client,
            PollParams {
                name: "deploys".into(),
                ..PollParams::default()
            },
        )
        .await
        .expect("bootstrap poll");
    assert!(first.events.is_empty());
    assert!(first.cursor.is_some());

    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 1})).with_event_id("evt-1"))
        .await
        .expect("emit");

    let second = events
        .poll(
            &client,
            PollParams {
                name: "deploys".into(),
                cursor: first.cursor,
                ..PollParams::default()
            },
        )
        .await
        .expect("resume poll");
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].event_id, "evt-1");
    assert!(!second.truncated);

    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 2})).with_event_id("evt-2"))
        .await
        .unwrap();
    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 3})).with_event_id("evt-3"))
        .await
        .unwrap();

    let one = events
        .poll(
            &client,
            PollParams {
                name: "deploys".into(),
                cursor: second.cursor,
                max_events: std::num::NonZeroUsize::new(1),
                ..PollParams::default()
            },
        )
        .await
        .expect("one-event page");
    assert_eq!(one.events.len(), 1);
    assert_eq!(one.events[0].event_id, "evt-2");
    assert!(one.has_more);
    let last = events
        .poll(
            &client,
            PollParams {
                name: "deploys".into(),
                cursor: one.cursor,
                max_events: std::num::NonZeroUsize::new(1),
                ..PollParams::default()
            },
        )
        .await
        .expect("resume after a full page");
    assert_eq!(last.events.len(), 1);
    assert_eq!(last.events[0].event_id, "evt-3");
    assert!(!last.has_more);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_delivers_emitted_events_with_a_cursor() {
    let extension = extension();
    let (client, events) = connect(extension.clone()).await;

    let mut stream = events
        .stream(
            &client,
            StreamParams {
                name: "deploys".into(),
                ..StreamParams::default()
            },
        )
        .await
        .expect("events/stream");

    let active = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("active timeout")
        .expect("active item");
    assert!(matches!(active, EventStreamItem::Active(_)), "{active:?}");

    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 7})).with_event_id("evt-7"))
        .await
        .unwrap();

    let mut delivered = None;
    for _ in 0..10 {
        let item = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("event timeout")
            .expect("event item");
        if let EventStreamItem::Event(event) = item {
            delivered = Some(event);
            break;
        }
    }
    let delivered = delivered.expect("push event");
    assert_eq!(delivered.event_id, "evt-7");
    assert!(delivered.cursor.is_some());
    assert!(stream.cursor().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_reconnects_from_the_last_acknowledged_cursor() {
    let extension = extension();
    let (client, events) = connect(extension.clone()).await;

    let mut first = events
        .stream(
            &client,
            StreamParams {
                name: "deploys".into(),
                ..StreamParams::default()
            },
        )
        .await
        .expect("events/stream");
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), first.next())
            .await
            .unwrap()
            .unwrap(),
        EventStreamItem::Active(_)
    ));
    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 1})).with_event_id("evt-1"))
        .await
        .unwrap();
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_secs(2), first.next())
            .await
            .unwrap()
            .unwrap()
        {
            EventStreamItem::Event(event) if event.event_id == "evt-1" => break,
            _ => continue,
        }
    }
    let cursor = first.cursor().expect("acknowledged cursor");
    drop(first);

    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 2})).with_event_id("evt-2"))
        .await
        .unwrap();
    let mut resumed = events
        .stream(
            &client,
            StreamParams {
                name: "deploys".into(),
                cursor: Some(cursor),
                ..StreamParams::default()
            },
        )
        .await
        .expect("resumed events/stream");
    let mut delivered = false;
    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_secs(2), resumed.next())
            .await
            .unwrap()
            .unwrap()
        {
            EventStreamItem::Event(event) if event.event_id == "evt-2" => {
                delivered = true;
                break;
            }
            _ => continue,
        }
    }
    assert!(
        delivered,
        "the event emitted while disconnected is replayed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn push_reports_transient_errors_and_honors_termination() {
    let extension = EventsExtension::builder()
        .event_source(event_type(), Arc::new(HooksOnly(FailingHooks)))
        .build()
        .unwrap();
    let (client, events) = connect(extension.clone()).await;
    let mut stream = events
        .stream(
            &client,
            StreamParams {
                name: "deploys".into(),
                ..StreamParams::default()
            },
        )
        .await
        .expect("events/stream");
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap(),
        EventStreamItem::Active(_)
    ));

    extension
        .emit(EventOccurrence::now("deploys", json!({"fail": true})))
        .await
        .unwrap();
    let mut transient = false;
    for _ in 0..10 {
        if let EventStreamItem::Error(error) =
            tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
        {
            assert_eq!(error.code, turbomcp::codes::INTERNAL_ERROR);
            transient = true;
            break;
        }
    }
    assert!(transient, "the stream stays open and reports the error");

    extension
        .emit(EventOccurrence::now("deploys", json!({"version": 3})).with_event_id("evt-3"))
        .await
        .unwrap();
    let mut delivered = false;
    for _ in 0..10 {
        if let EventStreamItem::Event(event) =
            tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
        {
            assert_eq!(event.event_id, "evt-3");
            delivered = true;
            break;
        }
    }
    assert!(delivered);

    assert!(extension.remove_event("deploys").await);
    let mut terminated = false;
    for _ in 0..10 {
        if let EventStreamItem::Terminated(error) =
            tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
        {
            assert_eq!(error.code, turbomcp::codes::NOT_FOUND);
            terminated = true;
            break;
        }
    }
    assert!(terminated);
}
