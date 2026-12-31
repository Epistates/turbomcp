//! Task-status notification subscriptions (SEP-2663 §Task Status Notifications).
//!
//! A client opens a `subscriptions/listen` stream with a `taskIds` filter; the
//! server records `(taskId → subscriber)` here and pushes `notifications/tasks`
//! (the full [`DetailedTask`](crate::wire::DetailedTask), minus `resultType`)
//! on each status change through the listen stream's
//! [`Peer`](turbomcp_service::Peer). Every pushed notification carries the
//! originating subscription's id verbatim in
//! `_meta["io.modelcontextprotocol/subscriptionId"]` (a spec MUST for
//! notifications delivered via a `subscriptions/listen` stream). A connection
//! that has closed is pruned on the spot, both when a push finds it closed and
//! when a new subscription is recorded, since a task that never changes status
//! is never pushed to and so never revisited.
//!
//! Task-status notifications are spec-**optional** — clients MUST be able to
//! poll `tasks/get` regardless — so a missing subscription simply means no push.

use parking_lot::Mutex;
use std::collections::HashMap;

use serde_json::{Value, json};
use turbomcp_core::{ConnectionId, JsonRpcMessage, JsonRpcNotification, RequestId};
use turbomcp_server::{TaskBackend, TaskOwner};
use turbomcp_service::{Delivery, Peer};

use crate::render;
use crate::wire::DetailedTask;

/// `notifications/tasks` — pushed to subscribers on a task's status change.
pub const NOTIFICATIONS_TASKS: &str = "notifications/tasks";

/// The reserved `_meta` key correlating a stream notification with its
/// subscription.
const SUBSCRIPTION_ID_KEY: &str = turbomcp_core::meta::keys::SUBSCRIPTION_ID;

/// One listening endpoint: the connection to deliver on and the listen
/// request's id (stamped into each notification's `_meta`).
#[derive(Clone)]
struct Subscriber {
    peer: Peer,
    subscription_id: RequestId,
}

impl Subscriber {
    fn same(&self, other: &Self) -> bool {
        self.peer.id() == other.peer.id() && self.subscription_id == other.subscription_id
    }
}

/// One subscribed task: whose it is (only its owner may subscribe, so this is
/// every subscriber's owner too) and who is listening.
struct Topic {
    owner: TaskOwner,
    subscribers: Vec<Subscriber>,
}

/// Maps each subscribed task id to the subscribers listening for its status.
#[derive(Default)]
pub(crate) struct TaskSubscriptions {
    inner: Mutex<HashMap<String, Topic>>,
}

/// Cap subscribers per task to prevent unbounded memory and notification
/// fan-out amplification from repeated `subscriptions/listen` calls.
const MAX_SUBSCRIBERS_PER_TASK: usize = 64;

/// Cap total `(task, subscription)` bindings per connection.
const MAX_SUBSCRIPTIONS_PER_CONNECTION: usize = 1024;

impl TaskSubscriptions {
    /// Of `task_ids`, the ones listen request `subscription_id` on `peer` may
    /// subscribe to: at most [`MAX_SUBSCRIPTIONS_PER_CONNECTION`] on the
    /// connection in all, and none to a task that already has
    /// [`MAX_SUBSCRIBERS_PER_TASK`] subscribers. The acknowledgement echoes
    /// these and [`subscribe`](Self::subscribe) records exactly them, so a
    /// client is never told it is subscribed to a task it won't hear about.
    pub(crate) fn admissible(
        &self,
        peer: &Peer,
        subscription_id: &RequestId,
        task_ids: Vec<String>,
    ) -> Vec<String> {
        let subscriber = Subscriber {
            peer: peer.clone(),
            subscription_id: subscription_id.clone(),
        };
        within_caps(&self.lock(), &subscriber, task_ids)
    }

    /// Record that the listen request `subscription_id` on `peer`, whose
    /// caller is `owner` and owns each of `task_ids`, wants status
    /// notifications for them. `task_ids` are the ones
    /// [`admissible`](Self::admissible) kept. The caps are checked again
    /// here, under the lock the recording takes: two listens checked before
    /// either was recorded can't pass them together. (Only then can one be
    /// acknowledged for a task it isn't recorded for.)
    pub(crate) fn subscribe(
        &self,
        peer: &Peer,
        subscription_id: &RequestId,
        task_ids: &[String],
        owner: &TaskOwner,
    ) {
        let subscriber = Subscriber {
            peer: peer.clone(),
            subscription_id: subscription_id.clone(),
        };
        let mut map = self.lock();
        // Reclaim subscribers whose connection has since closed.
        map.retain(|_, topic| {
            topic.subscribers.retain(|s| s.peer.is_open());
            !topic.subscribers.is_empty()
        });
        for task_id in &within_caps(&map, &subscriber, task_ids.to_vec()) {
            let topic = map.entry(task_id.clone()).or_insert_with(|| Topic {
                owner: owner.clone(),
                subscribers: Vec::new(),
            });
            if !topic.subscribers.iter().any(|s| s.same(&subscriber)) {
                topic.subscribers.push(subscriber.clone());
            }
        }
    }

    /// Atomically claim and remove the listed subscribers from `task_id` when
    /// delivering a terminal status, returning only the subset still registered.
    /// Prevents concurrent terminal pushes (e.g., `tasks/cancel` racing
    /// `TaskWork`) from delivering duplicate terminal notifications.
    fn claim_terminal(&self, task_id: &str, candidates: &[Subscriber]) -> Vec<Subscriber> {
        let mut map = self.lock();
        let Some(topic) = map.get_mut(task_id) else {
            return Vec::new();
        };
        let mut claimed = Vec::new();
        topic.subscribers.retain(|s| {
            if candidates.iter().any(|c| c.same(s)) {
                claimed.push(s.clone());
                false
            } else {
                true
            }
        });
        if topic.subscribers.is_empty() {
            map.remove(task_id);
        }
        claimed
    }

    /// Forget a single task topic (gone or terminal).
    pub(crate) fn remove_topic(&self, task_id: &str) {
        self.lock().remove(task_id);
    }

    /// Forget listen request `subscription_id` on `connection` (the client
    /// cancelled it). Empties are reclaimed.
    pub(crate) fn unsubscribe(&self, connection: &ConnectionId, subscription_id: &RequestId) {
        let mut map = self.lock();
        map.retain(|_, topic| {
            topic
                .subscribers
                .retain(|s| !(s.peer.id() == connection && &s.subscription_id == subscription_id));
            !topic.subscribers.is_empty()
        });
    }

    /// The task's owner and the subscribers listening to it.
    fn topic(&self, task_id: &str) -> Option<(TaskOwner, Vec<Subscriber>)> {
        self.lock()
            .get(task_id)
            .map(|topic| (topic.owner.clone(), topic.subscribers.clone()))
    }

    /// The task's owner when `target` is currently subscribed to `task_id`.
    fn subscriber_owner(&self, task_id: &str, target: &Subscriber) -> Option<TaskOwner> {
        let map = self.lock();
        let topic = map.get(task_id)?;
        topic
            .subscribers
            .iter()
            .any(|s| s.same(target))
            .then(|| topic.owner.clone())
    }

    /// Drop `peer`'s connection from every task's subscriber set (it has
    /// closed). Empties are reclaimed.
    fn drop_connection(&self, peer: &Peer) {
        let mut map = self.lock();
        map.retain(|_, topic| {
            topic.subscribers.retain(|s| s.peer.id() != peer.id());
            !topic.subscribers.is_empty()
        });
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, HashMap<String, Topic>> {
        self.inner.lock()
    }
}

/// Of `task_ids`, the ones `subscriber` may hold given what `map` holds: at
/// most [`MAX_SUBSCRIPTIONS_PER_CONNECTION`] on its connection in all, and
/// none on a task that already has [`MAX_SUBSCRIBERS_PER_TASK`] subscribers.
/// One it already holds always fits.
fn within_caps(
    map: &HashMap<String, Topic>,
    subscriber: &Subscriber,
    task_ids: Vec<String>,
) -> Vec<String> {
    let held = map
        .values()
        .flat_map(|t| t.subscribers.iter())
        .filter(|s| s.peer.id() == subscriber.peer.id())
        .count();
    let mut room = MAX_SUBSCRIPTIONS_PER_CONNECTION.saturating_sub(held);
    task_ids
        .into_iter()
        .filter(|id| match map.get(id) {
            Some(topic) if topic.subscribers.iter().any(|s| s.same(subscriber)) => true,
            Some(topic) if topic.subscribers.len() >= MAX_SUBSCRIBERS_PER_TASK => false,
            _ if room == 0 => false,
            _ => {
                room -= 1;
                true
            }
        })
        .collect()
}

/// How long a task's final status waits for room on a listener's queue.
const FINAL_STATUS_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Push `notifications/tasks` for `task_id` to every subscriber, pruning
/// connections whose writer has closed. No-op if nobody is subscribed or the
/// task is gone.
pub(crate) async fn push_status(subs: &TaskSubscriptions, store: &dyn TaskBackend, task_id: &str) {
    let Some((owner, subscribers)) = subs.topic(task_id) else {
        return;
    };
    let snapshot = match store.get(&owner, task_id).await {
        Ok(snapshot) => snapshot,
        Err(turbomcp_server::TaskError::NotFound) => {
            subs.remove_topic(task_id);
            return;
        }
        Err(_) => {
            // Transient backend unavailability: never wipe live subscriptions.
            return;
        }
    };
    let terminal = snapshot.status.is_terminal();
    // For terminal states, atomically claim subscribers before sending so two
    // concurrent terminal notifications (e.g. `tasks/cancel` + `TaskWork`)
    // never push duplicate terminal events to the same subscriber.
    let subscribers = if terminal {
        subs.claim_terminal(task_id, &subscribers)
    } else {
        subscribers
    };
    deliver_snapshot(subs, &subscribers, snapshot, terminal);
}

/// Push `notifications/tasks` for `task_id` to one specific subscriber only
/// (used for catch-up delivery on `activate` so existing subscribers do not
/// receive duplicate status snapshots).
pub(crate) async fn push_status_to(
    subs: &TaskSubscriptions,
    store: &dyn TaskBackend,
    task_id: &str,
    peer: &Peer,
    subscription_id: &RequestId,
) {
    let target = Subscriber {
        peer: peer.clone(),
        subscription_id: subscription_id.clone(),
    };
    let Some(owner) = subs.subscriber_owner(task_id, &target) else {
        return;
    };
    let snapshot = match store.get(&owner, task_id).await {
        Ok(snapshot) => snapshot,
        Err(turbomcp_server::TaskError::NotFound) => {
            subs.remove_topic(task_id);
            return;
        }
        Err(_) => {
            // Transient backend unavailability: never wipe live subscriptions.
            return;
        }
    };
    let terminal = snapshot.status.is_terminal();
    let subscribers = if terminal {
        subs.claim_terminal(task_id, std::slice::from_ref(&target))
    } else {
        vec![target]
    };
    deliver_snapshot(subs, &subscribers, snapshot, terminal);
}

fn deliver_snapshot(
    subs: &TaskSubscriptions,
    subscribers: &[Subscriber],
    snapshot: turbomcp_server::TaskSnapshot,
    terminal: bool,
) {
    if subscribers.is_empty() {
        return;
    }
    let mut base = Some(notification_params(&render::detailed(snapshot)));
    let last = subscribers.len() - 1;
    for (idx, subscriber) in subscribers.iter().enumerate() {
        let payload = if idx == last {
            base.take().expect("last subscriber takes base")
        } else {
            base.as_ref().expect("base available before last").clone()
        };
        let params = stamp_subscription_id(payload, &subscriber.subscription_id);
        let note: JsonRpcMessage =
            JsonRpcNotification::new(NOTIFICATIONS_TASKS, Some(params)).into();
        // Zero-clone happy path: only if the queue is full do we get `note` back.
        match subscriber.peer.offer_or_return(note) {
            Ok(Delivery::Closed) => subs.drop_connection(&subscriber.peer),
            Ok(_) => {}
            Err(unsent) => {
                if terminal {
                    // Bound concurrent final-status retry tasks so stalled
                    // subscribers cannot pin unbounded heap in detached spawns.
                    static FINAL_BUDGET: std::sync::LazyLock<
                        std::sync::Arc<tokio::sync::Semaphore>,
                    > = std::sync::LazyLock::new(|| {
                        std::sync::Arc::new(tokio::sync::Semaphore::new(64))
                    });
                    if let Ok(permit) = std::sync::Arc::clone(&*FINAL_BUDGET).try_acquire_owned() {
                        let peer = subscriber.peer.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ =
                                tokio::time::timeout(FINAL_STATUS_WAIT, peer.send_unsent(unsent))
                                    .await;
                        });
                    }
                }
            }
        }
    }
}

/// The `notifications/tasks` params: the full `DetailedTask` carries a
/// `resultType` (it doubles as the `tasks/get` result), but a notification
/// isn't a result — strip it (SEP-2663 §Task Status Notifications example).
fn notification_params(detailed: &DetailedTask) -> Value {
    let mut value = serde_json::to_value(detailed).unwrap_or(Value::Null);
    if let Some(obj) = value.as_object_mut() {
        obj.remove("resultType");
    }
    value
}

/// Stamp the subscription's id — verbatim, string or number — into the
/// notification's `_meta` (subscriptions spec: the server MUST include it on
/// every notification delivered via a listen stream).
fn stamp_subscription_id(mut params: Value, id: &RequestId) -> Value {
    let id_value = serde_json::to_value(id).unwrap_or(Value::Null);
    if let Some(obj) = params.as_object_mut() {
        let meta = obj
            .entry("_meta")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(meta_obj) = meta.as_object_mut() {
            meta_obj.insert(SUBSCRIPTION_ID_KEY.to_owned(), id_value);
        }
    } else {
        params = json!({ "_meta": { SUBSCRIPTION_ID_KEY: id_value } });
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("task-{i}")).collect()
    }

    /// Pruning only when a task's status changes leaves subscribers to a task
    /// that then goes quiet with nothing to reclaim on. Subscribing is where
    /// the map grows, so it is where the departed are cleared.
    #[test]
    fn subscribing_reclaims_the_connections_that_have_since_gone() {
        let subs = TaskSubscriptions::default();
        for i in 0..25 {
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let gone = Peer::new(format!("gone-{i}"), &tx);
            subs.subscribe(
                &gone,
                &RequestId::from(i64::from(i)),
                &task_ids(2),
                &TaskOwner::Anonymous,
            );
        }

        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let here = Peer::new("tasks-still-here", &tx);
        subs.subscribe(
            &here,
            &RequestId::from(99i64),
            &task_ids(1),
            &TaskOwner::Anonymous,
        );

        let map = subs.lock();
        assert_eq!(
            map.values()
                .map(|topic| topic.subscribers.len())
                .sum::<usize>(),
            1,
            "subscribers whose connections are gone must not outlive them"
        );
        assert_eq!(
            map["task-0"].subscribers[0].peer.id().as_str(),
            "tasks-still-here"
        );
    }

    /// A final status retires only the subscribers it reached. A listener
    /// that subscribed after the push took its list (between its own
    /// subscribe and its catch-up push) must still be there for that
    /// catch-up push to tell it the task is done.
    #[test]
    fn a_final_status_retires_only_the_subscribers_it_reached() {
        let subs = TaskSubscriptions::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let first = Peer::new("tasks-first", &tx);
        subs.subscribe(
            &first,
            &RequestId::from(1i64),
            &task_ids(1),
            &TaskOwner::Anonymous,
        );
        let (_, reached) = subs.topic("task-0").unwrap();

        let (tx2, _rx2) = tokio::sync::mpsc::channel(8);
        let late = Peer::new("tasks-late", &tx2);
        subs.subscribe(
            &late,
            &RequestId::from(2i64),
            &task_ids(1),
            &TaskOwner::Anonymous,
        );
        subs.claim_terminal("task-0", &reached);

        let (_, left) = subs
            .topic("task-0")
            .expect("the late listener is still subscribed");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].peer.id().as_str(), "tasks-late");
        subs.claim_terminal("task-0", &left);
        assert!(
            subs.topic("task-0").is_none(),
            "an empty topic is reclaimed"
        );
    }

    /// Two listens checked against the caps before either is recorded (each
    /// waits on its acknowledgement in between) can't pass the caps together:
    /// recording checks them again.
    #[test]
    fn concurrent_listens_stay_within_the_caps() {
        let subs = TaskSubscriptions::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("tasks-racing", &tx);
        let (one, two) = (RequestId::from(1i64), RequestId::from(2i64));
        let first = subs.admissible(&peer, &one, task_ids(MAX_SUBSCRIPTIONS_PER_CONNECTION));
        let other: Vec<String> = (0..MAX_SUBSCRIPTIONS_PER_CONNECTION)
            .map(|i| format!("other-{i}"))
            .collect();
        let second = subs.admissible(&peer, &two, other);
        subs.subscribe(&peer, &one, &first, &TaskOwner::Anonymous);
        subs.subscribe(&peer, &two, &second, &TaskOwner::Anonymous);
        let held: usize = subs.lock().values().map(|t| t.subscribers.len()).sum();
        assert!(
            held <= MAX_SUBSCRIPTIONS_PER_CONNECTION,
            "{held} bindings on one connection"
        );

        let subs = TaskSubscriptions::default();
        let mut admitted = Vec::new();
        for i in 0..=MAX_SUBSCRIBERS_PER_TASK {
            let peer = Peer::new(format!("tasks-listener-{i}"), &tx);
            let ids = subs.admissible(&peer, &one, task_ids(1));
            admitted.push((peer, ids));
        }
        for (peer, ids) in &admitted {
            subs.subscribe(peer, &one, ids, &TaskOwner::Anonymous);
        }
        let on_task = subs.topic("task-0").map_or(0, |(_, s)| s.len());
        assert!(
            on_task <= MAX_SUBSCRIBERS_PER_TASK,
            "{on_task} subscribers on one task"
        );
    }

    /// A task's final status reaches a listener whose queue is full when it
    /// finishes, once there's room: it's the one status that is never
    /// followed by another.
    #[tokio::test]
    async fn a_final_status_waits_for_a_listener_that_is_behind() {
        let store = turbomcp_server::TaskStore::default();
        let task = store
            .create(
                &TaskOwner::Anonymous,
                turbomcp_server::NewTask::new(None),
                turbomcp_core::CancellationToken::new(),
            )
            .await
            .unwrap();
        store
            .complete(
                &task.task_id,
                turbomcp_server::TaskOutcome::Completed(json!({ "content": [] })),
            )
            .await;
        let subs = TaskSubscriptions::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let peer = Peer::new("tasks-behind", &tx);
        subs.subscribe(
            &peer,
            &RequestId::from(1i64),
            std::slice::from_ref(&task.task_id),
            &TaskOwner::Anonymous,
        );
        // The queue is full when the status goes out.
        tx.send(JsonRpcNotification::new("filler", None).into())
            .await
            .unwrap();
        push_status(&subs, &store, &task.task_id).await;
        assert!(rx.recv().await.is_some(), "the filler");
        let last = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("the final status arrives once there is room")
            .expect("the connection is open");
        let turbomcp_core::JsonRpcMessage::Notification(note) = last else {
            panic!("expected a notification, got {last:?}");
        };
        assert_eq!(note.method, NOTIFICATIONS_TASKS);
    }

    /// What the acknowledgement echoes is exactly what gets recorded: a
    /// connection at its limit, or a task at its subscriber limit, is left
    /// out of it rather than acknowledged and then dropped.
    #[test]
    fn the_acknowledgement_lists_only_what_is_recorded() {
        let subs = TaskSubscriptions::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let full = Peer::new("tasks-full", &tx);
        let id = RequestId::from(1i64);
        let ids = task_ids(MAX_SUBSCRIPTIONS_PER_CONNECTION);
        assert_eq!(subs.admissible(&full, &id, ids.clone()), ids);
        subs.subscribe(&full, &id, &ids, &TaskOwner::Anonymous);
        assert!(
            subs.admissible(&full, &RequestId::from(2i64), vec!["more".into()])
                .is_empty(),
            "the connection is at its limit"
        );
        assert_eq!(
            subs.admissible(&full, &id, vec!["task-0".into()]),
            ["task-0"],
            "one it already holds is still admissible"
        );

        let busy = TaskSubscriptions::default();
        let mut open = Vec::new();
        for i in 0..MAX_SUBSCRIBERS_PER_TASK {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let peer = Peer::new(format!("tasks-busy-{i}"), &tx);
            busy.subscribe(&peer, &id, &task_ids(1), &TaskOwner::Anonymous);
            open.push((tx, rx));
        }
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let another = Peer::new("tasks-another", &tx);
        assert_eq!(
            busy.admissible(&another, &id, task_ids(2)),
            ["task-1"],
            "task-0 has its limit of subscribers"
        );
    }

    /// The same subscriber listening twice is recorded once, so a client that
    /// re-subscribes cannot inflate the fan-out for a task.
    #[test]
    fn subscribing_twice_records_one_subscriber() {
        let subs = TaskSubscriptions::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("tasks-dup", &tx);

        subs.subscribe(
            &peer,
            &RequestId::from(1i64),
            &task_ids(1),
            &TaskOwner::Anonymous,
        );
        subs.subscribe(
            &peer,
            &RequestId::from(1i64),
            &task_ids(1),
            &TaskOwner::Anonymous,
        );

        assert_eq!(subs.topic("task-0").unwrap().1.len(), 1);
    }

    #[test]
    fn dropping_a_connection_reclaims_its_empty_tasks() {
        let subs = TaskSubscriptions::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let peer = Peer::new("tasks-drop", &tx);

        subs.subscribe(
            &peer,
            &RequestId::from(1i64),
            &task_ids(3),
            &TaskOwner::Anonymous,
        );
        assert_eq!(subs.lock().len(), 3);

        subs.drop_connection(&peer);
        assert!(
            subs.lock().is_empty(),
            "a task with no subscribers left keeps no entry"
        );
    }
}
