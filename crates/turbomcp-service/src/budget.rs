//! One keyed admission budget for a transport's scarce per-caller places.
//!
//! Connections, long-lived streams, detached streams, WebSocket connections
//! and requests in flight all ask the same two questions: is there room on
//! this endpoint, and has this caller already taken its share? [`KeyedBudget`]
//! answers both against one global semaphore and one per-key table, so "per
//! client" means the same thing everywhere and every place is returned by
//! RAII on every exit path. A caller whose identity cannot be separated from
//! others ([`RateKey::Global`]) shares only the endpoint-wide limit.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::ratelimit::RateKey;

/// Tokio takes a usize at construction but a u32 when acquiring a batch.
pub(crate) fn drainable_capacity(requested: usize) -> u32 {
    requested.min(Semaphore::MAX_PERMITS).min(u32::MAX as usize) as u32
}

/// A key a [`KeyedBudget`] counts. Implement it for the identity a transport
/// already uses; a key that represents one shared bucket returns `true` from
/// [`is_shared`](BudgetKey::is_shared) and is held only to the global limit.
pub trait BudgetKey: Clone + Eq + Hash {
    /// Whether this is the one shared bucket rather than one caller's.
    fn is_shared(&self) -> bool {
        false
    }
}

impl BudgetKey for RateKey {
    fn is_shared(&self) -> bool {
        matches!(self, Self::Global)
    }
}

/// Why a [`KeyedBudget`] refused a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetExceeded {
    /// The endpoint-wide limit is full.
    Global,
    /// This caller already holds its share.
    PerKey,
}

impl core::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Global => f.write_str("the endpoint-wide budget is full"),
            Self::PerKey => f.write_str("the caller's share of the budget is full"),
        }
    }
}

impl std::error::Error for BudgetExceeded {}

/// How many places each key holds.
type Counts<K> = Arc<Mutex<HashMap<K, usize>>>;

/// Places under a global limit and a per-key limit, returned by RAII.
///
/// `per_key == 0` disables the per-key limit. A budget with no global limit
/// (built by [`per_key`](Self::per_key)) is the per-caller half of a pool
/// whose endpoint-wide half is enforced elsewhere.
#[derive(Clone)]
pub struct KeyedBudget<K: BudgetKey = RateKey> {
    global: Option<Arc<Semaphore>>,
    global_max: u32,
    per_key: usize,
    counts: Counts<K>,
}

impl<K: BudgetKey> KeyedBudget<K> {
    /// At most `global` places in all and `per_key` for any one caller.
    /// The global capacity is capped at the smaller of Tokio's semaphore
    /// limit and `u32::MAX` so shutdown can acquire every permit at once.
    #[must_use]
    pub fn new(global: usize, per_key: usize) -> Self {
        let global = drainable_capacity(global);
        Self {
            global: Some(Arc::new(Semaphore::new(global as usize))),
            global_max: global,
            per_key,
            counts: Arc::default(),
        }
    }

    /// A per-caller limit only; the endpoint-wide limit is another pool's.
    #[must_use]
    pub fn per_key(per_key: usize) -> Self {
        Self {
            global: None,
            global_max: 0,
            per_key,
            counts: Arc::default(),
        }
    }

    /// A global limit only, with no per-caller share.
    #[must_use]
    pub fn global(global: usize) -> Self {
        Self::new(global, 0)
    }

    /// Try to take the endpoint-wide place, if this budget has one.
    ///
    /// The permit is returned so a caller that learns the key later (an HTTP
    /// request before authentication) can hold the global place while it
    /// waits, then [`admit_with_global`](Self::admit_with_global).
    ///
    /// # Errors
    /// [`BudgetExceeded::Global`] when the endpoint-wide limit is full.
    pub fn try_acquire_global(&self) -> Result<Option<OwnedSemaphorePermit>, BudgetExceeded> {
        match &self.global {
            Some(slots) => Arc::clone(slots)
                .try_acquire_owned()
                .map(Some)
                .map_err(|_| BudgetExceeded::Global),
            None => Ok(None),
        }
    }

    /// Wait for the endpoint-wide place, if this budget has one. Used by an
    /// accept loop, which would rather stop accepting than accept and drop.
    ///
    /// # Panics
    ///
    /// Panics only if the budget's internal semaphore has been closed, which
    /// this type never does.
    pub async fn acquire_global(&self) -> Option<OwnedSemaphorePermit> {
        match &self.global {
            Some(slots) => Some(
                Arc::clone(slots)
                    .acquire_owned()
                    .await
                    .expect("the budget semaphore is never closed"),
            ),
            None => None,
        }
    }

    /// Take one caller's share, without touching the global limit.
    ///
    /// A shared key ([`BudgetKey::is_shared`]) takes no per-key place.
    ///
    /// # Errors
    /// [`BudgetExceeded::PerKey`] when this caller already holds its share.
    pub fn charge(&self, key: K) -> Result<BudgetSlot<K>, BudgetExceeded> {
        if self.per_key == 0 || key.is_shared() {
            return Ok(BudgetSlot {
                _permit: None,
                counted: None,
            });
        }
        let mut counts = self.counts.lock();
        let count = counts.entry(key.clone()).or_insert(0);
        if *count >= self.per_key {
            return Err(BudgetExceeded::PerKey);
        }
        *count += 1;
        Ok(BudgetSlot {
            _permit: None,
            counted: Some((Arc::clone(&self.counts), key)),
        })
    }

    /// Admit `key` using a global permit already acquired by
    /// [`acquire_global`](Self::acquire_global). The permit is dropped if the
    /// caller's share is full.
    ///
    /// # Errors
    /// [`BudgetExceeded::PerKey`] when this caller already holds its share.
    pub fn admit_with_global(
        &self,
        key: K,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<BudgetSlot<K>, BudgetExceeded> {
        let mut slot = self.charge(key)?;
        slot._permit = permit;
        Ok(slot)
    }

    /// Take a global place and one caller's share together.
    ///
    /// # Errors
    /// [`BudgetExceeded::Global`] or [`BudgetExceeded::PerKey`] when either
    /// limit is full.
    pub fn try_admit(&self, key: K) -> Result<BudgetSlot<K>, BudgetExceeded> {
        let permit = self.try_acquire_global()?;
        self.admit_with_global(key, permit)
    }

    /// Wait, until `deadline` at the latest, for every global place to come
    /// back: every admitted stream or connection has ended.
    pub async fn drained_by(&self, deadline: tokio::time::Instant) {
        let Some(slots) = &self.global else {
            return;
        };
        let _ = tokio::time::timeout_at(deadline, slots.acquire_many(self.global_max)).await;
    }

    /// How many places `key` holds.
    #[must_use]
    pub fn open(&self, key: &K) -> usize {
        self.counts.lock().get(key).copied().unwrap_or(0)
    }

    /// Whether no key holds a place (for tests and introspection).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.counts.lock().is_empty()
    }
}

/// One admitted place, returned when dropped.
#[derive(Debug)]
pub struct BudgetSlot<K: BudgetKey = RateKey> {
    _permit: Option<OwnedSemaphorePermit>,
    counted: Option<(Counts<K>, K)>,
}

impl<K: BudgetKey> Drop for BudgetSlot<K> {
    fn drop(&mut self) {
        let Some((counts, key)) = self.counted.take() else {
            return;
        };
        let mut counts = counts.lock();
        if let Some(count) = counts.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&key);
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
    fn extreme_limits_preserve_zero_and_drain_every_permit() {
        let closed = KeyedBudget::<RateKey>::global(0);
        assert!(matches!(
            closed.try_admit(ip(1)),
            Err(BudgetExceeded::Global)
        ));

        let budget = KeyedBudget::<RateKey>::global(usize::MAX);
        let held = budget.try_admit(ip(1)).unwrap();
        let slots = budget.global.as_ref().unwrap();
        assert!(slots.try_acquire_many(budget.global_max).is_err());
        drop(held);
        assert!(slots.try_acquire_many(budget.global_max).is_ok());
    }

    #[test]
    fn a_key_is_held_to_its_share_and_gets_it_back() {
        let budget = KeyedBudget::new(8, 2);
        let a = budget.try_admit(ip(1)).unwrap();
        let _b = budget.try_admit(ip(1)).unwrap();
        assert!(matches!(
            budget.try_admit(ip(1)),
            Err(BudgetExceeded::PerKey)
        ));
        assert!(
            budget.try_admit(ip(2)).is_ok(),
            "another client has its own share"
        );
        drop(a);
        assert!(budget.try_admit(ip(1)).is_ok());
    }

    #[test]
    fn the_global_limit_holds_across_keys() {
        let budget = KeyedBudget::new(2, 8);
        let _a = budget.try_admit(ip(1)).unwrap();
        let _b = budget.try_admit(ip(2)).unwrap();
        assert!(matches!(
            budget.try_admit(ip(3)),
            Err(BudgetExceeded::Global)
        ));
    }

    #[test]
    fn shared_keys_use_only_the_global_limit() {
        let budget = KeyedBudget::new(4, 1);
        let _a = budget.try_admit(RateKey::Global).unwrap();
        let _b = budget.try_admit(RateKey::Global).unwrap();
        assert!(budget.is_empty());
    }

    #[test]
    fn a_global_hold_becomes_a_slot_or_gives_the_place_back() {
        let budget = KeyedBudget::new(1, 1);
        let hold = budget.try_acquire_global().unwrap();
        assert!(hold.is_some());
        assert!(matches!(
            budget.try_acquire_global(),
            Err(BudgetExceeded::Global)
        ));
        let slot = budget.admit_with_global(ip(1), hold).unwrap();
        assert!(budget.admit_with_global(ip(1), None).is_err());
        drop(slot);
        assert!(budget.try_acquire_global().unwrap().is_some());
    }

    #[test]
    fn a_per_key_budget_has_no_global_limit() {
        let budget = KeyedBudget::<RateKey>::per_key(1);
        let _a = budget.try_admit(ip(1)).unwrap();
        assert!(matches!(
            budget.try_admit(ip(1)),
            Err(BudgetExceeded::PerKey)
        ));
        assert!(budget.try_admit(ip(2)).is_ok());
        assert!(budget.try_acquire_global().unwrap().is_none());
    }
}
