//! A request's place under a transport's in-flight limit, and who holds it.

use std::any::Any;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::OwnedSemaphorePermit;

/// The slot a request was admitted on: its place under a transport's
/// in-flight limit (the Streamable HTTP endpoint's `with_max_in_flight`).
///
/// The transport puts one on the request and gives the slot back when its
/// own part ends ([`release`](Self::release)). Whatever goes on running the
/// request's work past that point [takes](Self::take) the slot and holds it
/// until the work ends: a stream with a slot of its own, or a handler that
/// runs on after its request was abandoned. A slot taken leaves every clone
/// empty, so a clone something else keeps (a request context a handler
/// stored) never holds a place past the work.
#[derive(Clone, Debug)]
pub struct Admission(Arc<Mutex<Option<AdmissionSlot>>>);

/// A request's place, taken from its [`Admission`]: dropping it gives the
/// place back, with everything [charged](Admission::charge) to it.
#[derive(Debug)]
pub struct AdmissionSlot {
    _permit: OwnedSemaphorePermit,
    charged: Vec<Box<dyn Any + Send + Sync>>,
}

impl Admission {
    /// The slot `permit` holds.
    #[must_use]
    pub fn new(permit: OwnedSemaphorePermit) -> Self {
        Self(Arc::new(Mutex::new(Some(AdmissionSlot {
            _permit: permit,
            charged: Vec::new(),
        }))))
    }

    /// Hold `place` (a place under another limit, such as a per-caller one)
    /// for as long as the slot is held, and give it back with the slot, by
    /// whoever ends up holding it. On a slot already given back or taken,
    /// `place` is given back at once.
    pub fn charge(&self, place: impl Any + Send + Sync) {
        if let Some(slot) = self.0.lock().as_mut() {
            slot.charged.push(Box::new(place));
        }
    }

    /// Give the slot back, unless it has been taken.
    pub fn release(&self) {
        self.0.lock().take();
    }

    /// Take the slot, to hold until the work it admitted ends. `None` once
    /// taken or released.
    #[must_use]
    pub fn take(&self) -> Option<AdmissionSlot> {
        self.0.lock().take()
    }

    /// A guard that gives the slot back when it drops, unless it was taken
    /// by then: for the transport's own part of the request, however that
    /// part ends.
    #[must_use]
    pub fn release_on_drop(&self) -> ReleaseOnDrop {
        ReleaseOnDrop(self.clone())
    }
}

/// Gives an [`Admission`]'s slot back when dropped, unless it was taken.
#[derive(Debug)]
pub struct ReleaseOnDrop(Admission);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Semaphore;

    #[test]
    fn a_taken_slot_outlives_its_release() {
        let slots = Arc::new(Semaphore::new(1));
        let admission = Admission::new(Arc::clone(&slots).try_acquire_owned().unwrap());
        let kept = admission.clone();
        let held = admission.take();
        admission.release();
        assert_eq!(slots.available_permits(), 0, "the taker still holds it");
        assert!(kept.take().is_none(), "every clone is empty once taken");
        drop(held);
        assert_eq!(slots.available_permits(), 1);
    }

    /// What a request was charged goes with its slot, to whoever takes it,
    /// and comes back when the slot does: a handler running on past its
    /// abandoned request keeps its caller's share, not just the endpoint's.
    #[test]
    fn a_charge_travels_with_the_slot() {
        let slots = Arc::new(Semaphore::new(1));
        let shares = Arc::new(Semaphore::new(1));
        let admission = Admission::new(Arc::clone(&slots).try_acquire_owned().unwrap());
        admission.charge(Arc::clone(&shares).try_acquire_owned().unwrap());
        let held = admission.take();
        admission.release();
        assert_eq!(shares.available_permits(), 0, "the taker holds the charge");
        drop(held);
        assert_eq!(shares.available_permits(), 1);

        let admission = Admission::new(Arc::clone(&slots).try_acquire_owned().unwrap());
        admission.release();
        admission.charge(Arc::clone(&shares).try_acquire_owned().unwrap());
        assert_eq!(
            shares.available_permits(),
            1,
            "a charge on a released slot is given back at once"
        );
    }

    #[test]
    fn release_gives_back_a_slot_nobody_took() {
        let slots = Arc::new(Semaphore::new(1));
        let admission = Admission::new(Arc::clone(&slots).try_acquire_owned().unwrap());
        let _kept = admission.clone();
        admission.release();
        assert_eq!(
            slots.available_permits(),
            1,
            "a clone kept elsewhere holds nothing"
        );
    }
}
