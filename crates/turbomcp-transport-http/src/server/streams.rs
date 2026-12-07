//! What the endpoint's long-lived streams may hold: their own budget, apart
//! from the requests.
//!
//! A legacy `GET` stream or a `subscriptions/listen` stream stays open for as
//! long as the client keeps it, and a keep-alive every few seconds costs the
//! client nothing. When those streams counted against the request admission
//! pool, one client could open enough idle ones to refuse every request from
//! everyone. They now draw on a separate pool, capped per client too, and
//! give their request slot back the moment they become a stream.
//!
//! The same per-caller count keeps requests in flight fair: one caller may
//! hold only its share of the request admission pool.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

use axum::response::Response;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use turbomcp_service::RateKey;

use super::reject::{service_unavailable, too_many_for_client};

/// How many streams each caller has open.
type OpenCounts = Arc<Mutex<HashMap<RateKey, usize>>>;

/// Open long-lived streams: at most `max` in all and `per_client` for any one
/// caller. The endpoint keeps a second one for resumable `GET` streams
/// waiting, with no connection attached, to be resumed, and one for
/// requests in flight, per caller only.
#[derive(Clone)]
pub(super) struct StreamBudget {
    /// The endpoint-wide limit, unless another pool keeps it.
    slots: Option<Arc<Semaphore>>,
    /// The slots in all, for a WebSocket drain to wait for every one.
    #[cfg(any(feature = "websocket", feature = "websocket-server"))]
    max: usize,
    per_client: usize,
    open: OpenCounts,
    /// What it counts, for its refusals ("open streams").
    what: &'static str,
}

impl StreamBudget {
    pub(super) fn new(max: usize, per_client: usize) -> Self {
        Self {
            slots: Some(Arc::new(Semaphore::new(max))),
            #[cfg(any(feature = "websocket", feature = "websocket-server"))]
            max,
            per_client,
            open: Arc::default(),
            what: "open streams",
        }
    }

    /// Requests in flight, `per_client` for any one caller. The endpoint-wide
    /// limit is the admission pool's.
    pub(super) fn requests(per_client: usize) -> Self {
        Self {
            slots: None,
            #[cfg(any(feature = "websocket", feature = "websocket-server"))]
            max: 0,
            per_client,
            open: Arc::default(),
            what: "requests in flight",
        }
    }

    /// Wait, until `deadline` at the latest, for every slot to come back:
    /// every stream admitted has ended.
    #[cfg(any(feature = "websocket", feature = "websocket-server"))]
    pub(super) async fn drained_by(&self, deadline: tokio::time::Instant) {
        let Some(slots) = &self.slots else {
            return;
        };
        let all = u32::try_from(self.max).unwrap_or(u32::MAX);
        let _ = tokio::time::timeout_at(deadline, slots.acquire_many(all)).await;
    }

    /// A slot for one more stream from `client`, or the response refusing it:
    /// `503` when the endpoint as a whole is full, `429` when this caller is.
    ///
    /// A caller the endpoint cannot tell apart from others ([`RateKey::Global`]:
    /// no identity and no peer address, as under a router served without
    /// connect info) is held only to the endpoint-wide limit, since a
    /// per-client cap would be shared by everyone.
    pub(super) fn admit(&self, client: RateKey) -> Result<StreamSlot, Box<Response>> {
        let permit = match &self.slots {
            Some(slots) => match Arc::clone(slots).try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    return Err(Box::new(service_unavailable(&format!(
                        "too many {} on this endpoint",
                        self.what
                    ))));
                }
            },
            None => None,
        };
        let counted = if client == RateKey::Global {
            None
        } else {
            let mut open = self.open.lock();
            let count = open.entry(client.clone()).or_default();
            if *count >= self.per_client {
                return Err(Box::new(too_many_for_client(self.what)));
            }
            *count += 1;
            Some((Arc::clone(&self.open), client))
        };
        Ok(StreamSlot {
            _permit: permit,
            counted,
        })
    }
}

/// One open stream's share of the [`StreamBudget`], returned when the stream
/// ends (it travels inside the stream's state).
pub(super) struct StreamSlot {
    _permit: Option<OwnedSemaphorePermit>,
    counted: Option<(OpenCounts, RateKey)>,
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let Some((open, client)) = self.counted.take() else {
            return;
        };
        let mut open = open.lock();
        if let Some(count) = open.get_mut(&client) {
            *count -= 1;
            if *count == 0 {
                open.remove(&client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn ip(last: u8) -> RateKey {
        RateKey::Ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, last)))
    }

    #[test]
    fn a_client_is_held_to_its_share_and_gets_it_back() {
        let budget = StreamBudget::new(8, 2);
        let a = budget.admit(ip(1)).unwrap();
        let _b = budget.admit(ip(1)).unwrap();
        assert!(budget.admit(ip(1)).is_err());
        assert!(
            budget.admit(ip(2)).is_ok(),
            "another client has its own share"
        );
        drop(a);
        assert!(budget.admit(ip(1)).is_ok());
    }

    #[test]
    fn the_endpoint_limit_holds_across_clients() {
        let budget = StreamBudget::new(2, 8);
        let _a = budget.admit(ip(1)).unwrap();
        let _b = budget.admit(ip(2)).unwrap();
        assert!(budget.admit(ip(3)).is_err());
    }

    #[test]
    fn anonymous_callers_share_only_the_endpoint_limit() {
        let budget = StreamBudget::new(4, 1);
        let _a = budget.admit(RateKey::Global).unwrap();
        let _b = budget.admit(RateKey::Global).unwrap();
        assert!(budget.open.lock().is_empty());
    }
}
