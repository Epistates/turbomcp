//! At-most-once `requestState`: the opt-in seam, and an in-process store.

use std::collections::HashMap;
use std::time::SystemTime;

use async_trait::async_trait;
use parking_lot::Mutex;
use turbomcp_core::{McpError, McpResult};

/// Admits each MRTR `requestState` at most once: see
/// [`ServerBuilder::with_request_state_redeemer`](crate::ServerBuilder::with_request_state_redeemer).
///
/// Without one, a state is accepted as often as it comes back until it
/// expires, which is what makes a retry idempotent: a client whose answer
/// was lost (a dropped connection), or whose call failed for a passing
/// reason, retries with the same state and keeps every answer its user
/// gave. That suits handlers written the way MRTR asks, with the work before
/// an elicitation idempotent. A handler that acts on the answers and must
/// not act on them twice needs the server to refuse a state it has seen,
/// and the spec asks a server that needs that to enforce it itself.
///
/// The server redeems a state once its seal, request binding, principal and
/// expiry have all been checked, so another principal's stolen state can't
/// spend the owner's. It does so before the handler runs, so a state whose
/// handler then fails is spent too: at most once, not exactly once.
#[async_trait]
pub trait RequestStateRedeemer: Send + Sync + 'static {
    /// Record the state `id` as redeemed, and say whether this was the first
    /// time: `Ok(true)` admits the request, `Ok(false)` refuses it as the
    /// uniform `-32602` an invalid state gets.
    ///
    /// Of concurrent calls with one `id`, exactly one may see `Ok(true)`, so
    /// the check and the record must be one atomic step (Redis
    /// `SET <id> 1 NX PXAT <expires>`, say). The state is refused anyway once
    /// `expires` passes, so the record need not outlive it. An `Err` refuses
    /// the request with that error.
    async fn redeem(&self, id: &str, expires: SystemTime) -> McpResult<bool>;
}

/// An in-process [`RequestStateRedeemer`], for a server that runs as one
/// process. Every replica keeps its own record, so behind a load balancer a
/// state redeemed on one replica is accepted once more by each of the
/// others: give replicas a store they share instead. A restart forgets
/// every redemption, and the states sealed before it are accepted again
/// when the keys are configured
/// ([`with_state_keys`](crate::ServerBuilder::with_state_keys)).
///
/// It holds at most `capacity` unexpired redemptions (65,536 by default).
/// A full one refuses new redemptions with an internal error rather than
/// forget one that hasn't expired, which would let it be replayed.
#[derive(Debug)]
pub struct LocalRedeemer {
    redeemed: Mutex<Redeemed>,
    capacity: usize,
}

#[derive(Debug, Default)]
struct Redeemed {
    /// Each redeemed id, and when its state expires.
    expires: HashMap<String, SystemTime>,
    /// No record here expires before this, so a full table with nothing
    /// expired isn't swept on every redemption.
    earliest: Option<SystemTime>,
}

impl LocalRedeemer {
    /// The capacity [`new`](Self::new) gives.
    pub const DEFAULT_CAPACITY: usize = 65_536;

    /// A redeemer holding up to [`DEFAULT_CAPACITY`](Self::DEFAULT_CAPACITY)
    /// redemptions.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }

    /// A redeemer holding up to `capacity` unexpired redemptions (at least
    /// one).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            redeemed: Mutex::new(Redeemed::default()),
            capacity: capacity.max(1),
        }
    }

    fn redeem_now(&self, id: &str, expires: SystemTime, now: SystemTime) -> McpResult<bool> {
        let mut redeemed = self.redeemed.lock();
        if redeemed.expires.contains_key(id) {
            return Ok(false);
        }
        if redeemed.expires.len() >= self.capacity && redeemed.earliest.is_some_and(|e| e <= now) {
            redeemed.expires.retain(|_, expires| *expires > now);
            redeemed.earliest = redeemed.expires.values().min().copied();
        }
        if redeemed.expires.len() >= self.capacity {
            return Err(McpError::internal(format!(
                "the request state redeemer holds {} unexpired states, its capacity; raise it \
                 with `LocalRedeemer::with_capacity`",
                self.capacity
            )));
        }
        redeemed.expires.insert(id.to_owned(), expires);
        redeemed.earliest = Some(redeemed.earliest.map_or(expires, |e| e.min(expires)));
        Ok(true)
    }
}

impl Default for LocalRedeemer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RequestStateRedeemer for LocalRedeemer {
    async fn redeem(&self, id: &str, expires: SystemTime) -> McpResult<bool> {
        self.redeem_now(id, expires, SystemTime::now())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    /// Of many concurrent redemptions of one state, exactly one is admitted.
    #[test]
    fn concurrent_redemptions_of_one_state_admit_exactly_one() {
        let redeemer = Arc::new(LocalRedeemer::new());
        let expires = SystemTime::now() + Duration::from_secs(60);
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let admitted = (0..16)
            .map(|_| {
                let redeemer = Arc::clone(&redeemer);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    redeemer
                        .redeem_now("state", expires, SystemTime::now())
                        .unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|admitted| *admitted)
            .count();
        assert_eq!(admitted, 1);
    }

    /// A full redeemer makes room by dropping expired records, and refuses
    /// rather than forget one that hasn't expired.
    #[test]
    fn a_full_redeemer_drops_only_expired_records() {
        let redeemer = LocalRedeemer::with_capacity(2);
        let now = SystemTime::now();
        let soon = now + Duration::from_secs(1);
        let later = now + Duration::from_secs(60);
        assert!(redeemer.redeem_now("a", soon, now).unwrap());
        assert!(redeemer.redeem_now("b", later, now).unwrap());
        assert!(redeemer.redeem_now("c", later, now).is_err(), "full");

        let after_a = now + Duration::from_secs(2);
        assert!(
            redeemer.redeem_now("c", later, after_a).unwrap(),
            "a expired"
        );
        assert!(
            !redeemer.redeem_now("b", later, after_a).unwrap(),
            "b is kept"
        );
    }
}
