//! Per-stream push delivery. Producers never wait for hooks or a writer.

use super::*;
use std::num::NonZeroUsize;
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
pub(super) struct PushLimits {
    items: usize,
    bytes: usize,
}

impl Default for PushLimits {
    fn default() -> Self {
        Self::new(128, 4 * 1024 * 1024)
    }
}

impl PushLimits {
    pub fn new(items: usize, bytes: usize) -> Self {
        Self {
            items: items.clamp(1, tokio::sync::Semaphore::MAX_PERMITS),
            bytes: bytes.max(1),
        }
    }

    fn check(self, count: usize, bytes: usize) -> Result<(), McpError> {
        if count > self.items {
            return Err(errors::resource_exhausted("events", Some(self.items)));
        }
        if bytes > self.bytes {
            return Err(errors::resource_exhausted("bytes", Some(self.bytes)));
        }
        Ok(())
    }
}

// Count the wire representation without retaining a second serialized copy.
fn size(event: &EventOccurrence) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, event).map_or(usize::MAX, |_| counter.0)
}

#[derive(Default)]
struct Pending {
    items: usize,
    bytes: usize,
}

pub(super) struct Delivery {
    pub event: Arc<EventOccurrence>,
    bytes: usize,
    pending: Arc<Mutex<Pending>>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let mut pending = self.pending.lock();
        pending.items -= 1;
        pending.bytes -= self.bytes;
    }
}

pub(super) struct PushSubscriber {
    pub name: String,
    limits: PushLimits,
    pending: Arc<Mutex<Pending>>,
    tx: mpsc::Sender<Delivery>,
    // A terminal signal must not compete with data for a queue slot.
    stop: Option<oneshot::Sender<JsonRpcError>>,
}

impl PushSubscriber {
    pub fn new(
        name: String,
        limits: PushLimits,
    ) -> (
        Self,
        mpsc::Receiver<Delivery>,
        oneshot::Receiver<JsonRpcError>,
    ) {
        let (tx, rx) = mpsc::channel(limits.items);
        let (stop, stopped) = oneshot::channel();
        (
            Self {
                name,
                limits,
                pending: Arc::default(),
                tx,
                stop: Some(stop),
            },
            rx,
            stopped,
        )
    }

    pub fn terminate(&mut self, error: JsonRpcError) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(error);
        }
    }

    fn offer(&mut self, event: &Arc<EventOccurrence>, bytes: usize) {
        let mut pending = self.pending.lock();
        if let Err(error) = self
            .limits
            .check(pending.items + 1, pending.bytes.saturating_add(bytes))
        {
            drop(pending);
            self.terminate(errors::wire_error(&error));
            return;
        }
        pending.items += 1;
        pending.bytes += bytes;
        drop(pending);
        let delivery = Delivery {
            event: Arc::clone(event),
            bytes,
            pending: Arc::clone(&self.pending),
        };
        // The reservation includes in-flight work, so a live receiver always
        // has capacity here. A cancelled receiver releases the charge on drop.
        let _ = self.tx.try_send(delivery);
    }
}

pub(super) fn fanout(
    subscribers: &Mutex<HashMap<String, PushSubscriber>>,
    event: &Arc<EventOccurrence>,
) {
    // Registration is excluded by the delivery gate. Only removals can
    // race this fast path, so counting outside the map lock is safe.
    if subscribers.lock().is_empty() {
        return;
    }
    let bytes = size(event);
    for subscriber in subscribers.lock().values_mut() {
        if subscriber.name == event.name && subscriber.stop.is_some() {
            subscriber.offer(event, bytes);
        }
    }
}

// Release admission even if a transport aborts the stream future during
// replay, a source hook or a blocked send.
struct Registration<'a> {
    inner: &'a Inner,
    key: Option<String>,
    source: Arc<dyn EventSource>,
    subscription: SubscriptionContext,
    subscribed: bool,
}

impl Registration<'_> {
    fn unregister(&mut self) {
        if let Some(key) = self.key.take() {
            self.inner.push.lock().remove(&key);
        }
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.unregister();
        if self.subscribed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let source = Arc::clone(&self.source);
            let subscription = self.subscription.clone();
            runtime.spawn(async move {
                source.on_unsubscribe(&subscription).await;
            });
        }
    }
}

impl EventsExtension {
    pub(super) async fn stream(
        &self,
        request: JsonRpcRequest,
        context: RequestContext,
    ) -> Result<Value, McpError> {
        let params: StreamParams = parse(request.params.unwrap_or(Value::Null))?;
        let event = self.event_for(&params.name, DeliveryMode::Push)?;
        validate_arguments(&event, &params.arguments)?;
        check_header_mirrors(&context, &event.header_params, &params.arguments)?;
        let peer = context.extensions.get::<Peer>().cloned().ok_or_else(|| {
            McpError::invalid_request("events/stream requires a streaming transport")
        })?;
        let cancellation = context.cancellation.clone();
        let subscription = SubscriptionContext {
            name: params.name.clone(),
            arguments: params.arguments.clone(),
            principal: context.identity.principal_key(),
            subscription_id: Some(request.id.clone()),
            request: context,
        };
        event.source.authorize(&subscription).await?;
        let key = push_key(peer.id(), &request.id);
        let (subscriber, rx, stopped) =
            PushSubscriber::new(params.name.clone(), self.inner.push_limits);
        let replay = {
            let _gate = self.inner.delivery_gate.lock().await;
            let window = if event.source.poll_backed() {
                None
            } else {
                Some(
                    event
                        .ring
                        .lock()
                        .push_window(params.cursor.as_deref(), params.max_age_ms)
                        .map_err(|_| McpError::invalid_params("invalid event cursor"))?,
                )
            };
            self.insert_push(key.clone(), subscriber)?;
            window
        };
        let mut registration = Registration {
            inner: &self.inner,
            key: Some(key),
            source: Arc::clone(&event.source),
            subscription,
            subscribed: false,
        };
        let stream = Stream {
            peer: &peer,
            event: &event,
            params: &params,
            subscription: &registration.subscription,
            id: &request.id,
            heartbeat: self.heartbeat(params.heartbeat_ms),
            inner: &self.inner,
        };
        let mut active = false;
        let outcome = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Ok(()),
            reason = stopped => reason.map_or(Ok(()), Err),
            result = async {
                // Only pair cleanup with a hook that was actually started.
                // Even a partially provisioned subscription needs teardown.
                registration.subscribed = true;
                event.source.on_subscribe(&registration.subscription).await;
                stream.run(replay, rx, &mut active).await
            } => result,
        };
        // Keep admission until the bounded terminal send finishes. The queue
        // and any unfinished replay were dropped by the select above.
        let result = match outcome {
            Ok(()) => Ok(stream_result(&request.id)),
            Err(error) => {
                let terminal = stream.error(NOTIFICATIONS_EVENTS_TERMINATED, error.clone());
                // Before activation, respond directly to the original request.
                let delivered = active
                    && tokio::select! {
                        _ = cancellation.cancelled() => true,
                        result = tokio::time::timeout(Duration::from_secs(1), terminal) => result.unwrap_or(false),
                    };
                if delivered {
                    Ok(stream_result(&request.id))
                } else {
                    // Never report a clean end if even the terminal notification
                    // could not fit on the transport.
                    let mut failure = McpError::rpc(error.code, error.message);
                    if let Some(data) = error.data {
                        failure = failure.with_data(data);
                    }
                    Err(failure)
                }
            }
        };
        registration.unregister();
        if std::mem::take(&mut registration.subscribed) {
            event
                .source
                .on_unsubscribe(&registration.subscription)
                .await;
        }
        result
    }
}

struct Stream<'a> {
    peer: &'a Peer,
    event: &'a RegisteredEvent,
    params: &'a StreamParams,
    subscription: &'a SubscriptionContext,
    id: &'a RequestId,
    heartbeat: Duration,
    inner: &'a Inner,
}

impl Stream<'_> {
    async fn error(&self, method: &str, error: JsonRpcError) -> bool {
        let params = StreamErrorParams {
            error,
            meta: subscription_meta(self.id),
        };
        send_notification(
            self.peer,
            method,
            serde_json::to_value(params).unwrap_or(Value::Null),
        )
        .await
    }

    async fn active(&self, cursor: Option<String>, truncated: bool) -> bool {
        let params = ActiveParams {
            cursor,
            truncated,
            heartbeat_ms: self.heartbeat.as_millis() as u64,
            meta: subscription_meta(self.id),
        };
        send_notification(
            self.peer,
            NOTIFICATIONS_EVENTS_ACTIVE,
            serde_json::to_value(params).unwrap_or(Value::Null),
        )
        .await
    }

    async fn broadcast(
        &self,
        occurrence: &EventOccurrence,
        seq: Option<u64>,
        cursor: &mut Option<String>,
        last_sent: &mut tokio::time::Instant,
    ) -> Result<bool, JsonRpcError> {
        let source = &self.event.source;
        source
            .authorize(self.subscription)
            .await
            .map_err(|e| errors::wire_error(&e))?;
        if !source.matches(self.subscription, occurrence).await {
            return Ok(true);
        }
        let mut event = match source.transform(self.subscription, occurrence).await {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(true),
            Err(error) => {
                *last_sent = tokio::time::Instant::now();
                return Ok(self
                    .error(NOTIFICATIONS_EVENTS_ERROR, errors::wire_error(&error))
                    .await);
            }
        };
        if !source.supports_replay() {
            event.cursor = None;
        } else if let Some(seq) = seq {
            event.cursor = Some(cursor::Cursor::encode(
                self.inner.epoch,
                &self.params.name,
                seq,
            ));
        } else if !source.poll_backed() {
            event.cursor.clone_from(&occurrence.cursor);
        }
        self.inner
            .push_limits
            .check(1, size(&event))
            .map_err(|e| errors::wire_error(&e))?;
        if !send_event(self.peer, self.id, &event).await {
            return Ok(false);
        }
        *last_sent = tokio::time::Instant::now();
        *cursor = event.cursor;
        Ok(true)
    }

    async fn poll(&self, cursor: Option<String>) -> Result<PollBatch, McpError> {
        let limits = self.inner.push_limits;
        let mut batch = self
            .event
            .source
            .poll(SourceRequest {
                name: self.params.name.clone(),
                arguments: self.params.arguments.clone(),
                cursor,
                max_age_ms: self.params.max_age_ms,
                max_events: NonZeroUsize::new(limits.items),
                request: self.subscription.request.clone(),
            })
            .await?;
        if !self.event.source.supports_replay() {
            batch.cursor = None;
            batch.truncated = false;
            for event in &mut batch.events {
                event.cursor = None;
            }
        }
        if let Some(last) = batch.events.last_mut()
            && last.cursor.is_none()
        {
            last.cursor.clone_from(&batch.cursor);
        }
        let mut bytes = 0usize;
        limits.check(batch.events.len(), 0)?;
        for event in &batch.events {
            bytes = bytes.saturating_add(size(event));
            limits.check(1, bytes)?;
        }
        Ok(batch)
    }

    async fn run(
        &self,
        window: Option<cursor::PushWindow>,
        mut rx: mpsc::Receiver<Delivery>,
        active: &mut bool,
    ) -> Result<(), JsonRpcError> {
        let mut cursor = self.params.cursor.clone();
        let mut next_poll = tokio::time::Instant::now();
        let mut last_sent = tokio::time::Instant::now();
        if let Some(mut window) = window {
            let replayable = self.event.source.supports_replay();
            cursor = replayable.then(|| window.cursor.clone());
            if !self
                .active(cursor.clone(), replayable && window.truncated)
                .await
            {
                return Ok(());
            }
            *active = true;
            loop {
                tokio::task::consume_budget().await;
                let next = window.next(&self.event.ring.lock()).map_err(|_| {
                    errors::wire_error(&errors::resource_exhausted(
                        "events",
                        Some(self.inner.emit_max_events),
                    ))
                })?;
                let Some((seq, event)) = next else {
                    break;
                };
                self.inner
                    .push_limits
                    .check(1, size(&event))
                    .map_err(|e| errors::wire_error(&e))?;
                if !self
                    .broadcast(&event, Some(seq), &mut cursor, &mut last_sent)
                    .await?
                {
                    return Ok(());
                }
            }
        }
        let mut heartbeat_tick = tokio::time::interval(self.heartbeat);
        heartbeat_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut initial = self.event.source.poll_backed();
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(next_poll), if self.event.source.poll_backed() => {
                    let batch = match self.poll(cursor.clone()).await {
                        Ok(batch) => batch,
                        Err(error) => {
                            let error = errors::wire_error(&error);
                            if initial || matches!(error.code, turbomcp_core::codes::FORBIDDEN | turbomcp_core::codes::NOT_FOUND | turbomcp_core::codes::UNSUPPORTED | turbomcp_core::codes::RESOURCE_EXHAUSTED) {
                                return Err(error);
                            }
                            if !self.error(NOTIFICATIONS_EVENTS_ERROR, error).await { return Ok(()); }
                            last_sent = tokio::time::Instant::now();
                            next_poll = last_sent + self.inner.push_poll_interval;
                            continue;
                        }
                    };
                    if initial || batch.truncated {
                        // A batch's end position is safe only after its last event.
                        if batch.events.is_empty() || !self.event.source.supports_replay() {
                            cursor.clone_from(&batch.cursor);
                        }
                        if !self.active(cursor.clone(), batch.truncated).await { return Ok(()); }
                        *active = true;
                        last_sent = tokio::time::Instant::now();
                    }
                    for event in batch.events {
                        if !send_event(self.peer, self.id, &event).await { return Ok(()); }
                        last_sent = tokio::time::Instant::now();
                    }
                    cursor = batch.cursor;
                    let delay = if batch.has_more { Duration::ZERO }
                        else if initial { self.inner.push_poll_interval }
                        else { Duration::from_millis(batch.next_poll_ms.max(100)) };
                    initial = false;
                    next_poll = tokio::time::Instant::now() + delay;
                }
                delivery = rx.recv(), if !initial => {
                    let Some(delivery) = delivery else { return Ok(()); };
                    if !self.broadcast(&delivery.event, None, &mut cursor, &mut last_sent).await? { return Ok(()); }
                }
                _ = heartbeat_tick.tick(), if !initial => {
                    if last_sent.elapsed() >= self.heartbeat {
                        let beat = HeartbeatParams { cursor: cursor.clone(), meta: subscription_meta(self.id) };
                        if !send_notification(self.peer, NOTIFICATIONS_EVENTS_HEARTBEAT, serde_json::to_value(beat).unwrap_or(Value::Null)).await { return Ok(()); }
                        last_sent = tokio::time::Instant::now();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::time::timeout;

    struct Reader {
        tx: mpsc::Sender<JsonRpcMessage>,
        rx: mpsc::Receiver<JsonRpcMessage>,
        cancel: turbomcp_core::CancellationToken,
        task: tokio::task::JoinHandle<Result<Value, McpError>>,
    }

    impl Reader {
        fn start(extension: &EventsExtension, name: &'static str, cursor: Option<String>) -> Self {
            let (tx, rx) = mpsc::channel(1);
            let mut context = RequestContext::default();
            context.extensions.insert(Peer::new(name, &tx));
            let cancel = context.cancellation.clone();
            let request = JsonRpcRequest::new(
                1,
                EVENTS_STREAM,
                Some(json!({"name":"x", "cursor": cursor})),
            );
            let extension = extension.clone();
            let task = tokio::spawn(async move { extension.stream(request, context).await });
            Self {
                tx,
                rx,
                cancel,
                task,
            }
        }

        async fn full(&self) {
            timeout(Duration::from_secs(2), async {
                while self.tx.capacity() > 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("writer should fill");
        }

        async fn read(&mut self, method: &str) -> Value {
            let note = timeout(Duration::from_secs(2), self.rx.recv())
                .await
                .unwrap()
                .unwrap();
            let value = serde_json::to_value(note).unwrap();
            assert_eq!(value["method"], method, "{value}");
            value["params"].clone()
        }

        async fn finish(self) {
            self.cancel.cancel();
            timeout(Duration::from_secs(2), self.task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
    }

    fn builder() -> EventsExtensionBuilder {
        EventsExtension::builder().event(EventType::new("x", "test", json!({}), json!({})))
    }

    async fn emit(extension: &EventsExtension, n: usize) {
        timeout(
            Duration::from_secs(1),
            extension.emit(EventOccurrence::now("x", json!({"n":n})).with_event_id(n.to_string())),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn stalled_replay_terminates_without_delaying_a_live_peer_and_can_resume() {
        let extension = builder().with_push_buffer(2, 4096).build().unwrap();
        let mut live = Reader::start(&extension, "live", None);
        let start = live.read(NOTIFICATIONS_EVENTS_ACTIVE).await["cursor"]
            .as_str()
            .unwrap()
            .to_owned();
        for n in 0..4 {
            emit(&extension, n).await;
            assert_eq!(live.read(NOTIFICATIONS_EVENTS_EVENT).await["data"]["n"], n);
        }
        // Leave active in the one-slot writer. Replay cannot send its first
        // event, and new broadcasts must fit the separate live backlog.
        let mut stalled = Reader::start(&extension, "slow", Some(start.clone()));
        stalled.full().await;
        for n in 4..7 {
            emit(&extension, n).await;
            assert_eq!(live.read(NOTIFICATIONS_EVENTS_EVENT).await["data"]["n"], n);
        }
        assert_eq!(
            stalled.read(NOTIFICATIONS_EVENTS_ACTIVE).await["cursor"],
            start
        );
        let terminal = stalled.read(NOTIFICATIONS_EVENTS_TERMINATED).await;
        assert_eq!(
            terminal["error"]["code"],
            turbomcp_core::codes::RESOURCE_EXHAUSTED
        );
        assert_eq!(terminal["error"]["data"]["limit"], "events");
        stalled.finish().await;
        let mut resumed = Reader::start(&extension, "slow", Some(start));
        assert_eq!(
            resumed.read(NOTIFICATIONS_EVENTS_ACTIVE).await["truncated"],
            false
        );
        for n in 0..7 {
            assert_eq!(
                resumed.read(NOTIFICATIONS_EVENTS_EVENT).await["data"]["n"],
                n
            );
        }
        resumed.finish().await;
        live.finish().await;
        assert!(extension.inner.push.lock().is_empty());
    }

    #[tokio::test]
    async fn byte_budget_counts_in_flight_and_releases_on_drop() {
        let event = Arc::new(EventOccurrence::now("x", json!({"text":"\n☀"})));
        let bytes = serde_json::to_vec(&event).unwrap().len();
        assert_eq!(size(&event), bytes);
        let (mut subscriber, mut rx, stopped) =
            PushSubscriber::new("x".into(), PushLimits::new(5, bytes));
        subscriber.offer(&event, bytes);
        drop(rx.try_recv().unwrap());
        subscriber.offer(&event, bytes);
        let pending = rx.try_recv().unwrap();
        subscriber.offer(&event, bytes);
        assert_eq!(stopped.await.unwrap().data.unwrap()["limit"], "bytes");
        drop(pending);
        assert_eq!(subscriber.pending.lock().bytes, 0);
    }

    #[tokio::test]
    async fn oversize_live_and_replay_never_advertise_a_later_position() {
        let extension = builder().with_push_buffer(8, 64).build().unwrap();
        let mut reader = Reader::start(&extension, "small", None);
        let start = reader.read(NOTIFICATIONS_EVENTS_ACTIVE).await["cursor"]
            .as_str()
            .unwrap()
            .to_owned();
        emit(&extension, 0).await;
        assert_eq!(
            reader.read(NOTIFICATIONS_EVENTS_TERMINATED).await["error"]["data"]["limit"],
            "bytes"
        );
        reader.finish().await;
        let mut replay = Reader::start(&extension, "small", Some(start.clone()));
        assert_eq!(
            replay.read(NOTIFICATIONS_EVENTS_ACTIVE).await["cursor"],
            start
        );
        assert_eq!(
            replay.read(NOTIFICATIONS_EVENTS_TERMINATED).await["error"]["data"]["limit"],
            "bytes"
        );
        replay.finish().await;
    }

    #[derive(Default)]
    struct Lifecycle {
        ended: AtomicUsize,
    }

    #[async_trait]
    impl EventHooks for Lifecycle {
        async fn on_unsubscribe(&self, _: &SubscriptionContext) {
            self.ended.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[async_trait]
    impl EventSource for Lifecycle {
        async fn poll(&self, request: SourceRequest) -> Result<PollBatch, McpError> {
            assert_eq!(request.max_events.unwrap().get(), 2);
            Ok(PollBatch {
                events: vec![EventOccurrence::now("x", json!({}))],
                cursor: Some("end".into()),
                truncated: true,
                has_more: false,
                next_poll_ms: 1000,
            })
        }
    }

    #[tokio::test]
    async fn cancellation_before_activation_does_not_unsubscribe_an_unstarted_source() {
        let lifecycle = Arc::new(Lifecycle::default());
        let extension = builder().source("x", lifecycle.clone()).build().unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let mut context = RequestContext::default();
        context.extensions.insert(Peer::new("cancelled", &tx));
        context.cancellation.cancel();
        let request = JsonRpcRequest::new(1, EVENTS_STREAM, Some(json!({"name":"x"})));
        extension.stream(request, context).await.unwrap();
        assert_eq!(lifecycle.ended.load(Ordering::Relaxed), 0);
        assert!(extension.inner.push.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_terminal_send_falls_back_to_rpc_error_and_releases_admission() {
        let lifecycle = Arc::new(Lifecycle::default());
        let extension = builder()
            .source("x", lifecycle.clone())
            .with_push_buffer(2, 4096)
            .with_max_push_subscriptions(1)
            .build()
            .unwrap();
        let mut reader = Reader::start(&extension, "blocked", Some("start".into()));
        reader.full().await;
        for n in 0..3 {
            emit(&extension, n).await;
        }
        let error = timeout(Duration::from_secs(2), reader.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(
            errors::wire_error(&error).code,
            turbomcp_core::codes::RESOURCE_EXHAUSTED
        );
        let active = serde_json::to_value(reader.rx.try_recv().unwrap()).unwrap();
        assert_eq!(active["params"]["cursor"], "start");
        assert_eq!(lifecycle.ended.load(Ordering::Relaxed), 1);
        assert!(extension.inner.push.lock().is_empty());

        let mut next = Reader::start(&extension, "blocked", None);
        next.read(NOTIFICATIONS_EVENTS_ACTIVE).await;
        next.full().await;
        next.task.abort();
        assert!(next.task.await.unwrap_err().is_cancelled());
        tokio::task::yield_now().await;
        assert!(extension.inner.push.lock().is_empty());
        assert_eq!(lifecycle.ended.load(Ordering::Relaxed), 2);
    }
}
