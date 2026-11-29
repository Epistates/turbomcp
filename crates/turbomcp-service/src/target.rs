//! Whether a request's named target (its tool) was found.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once the server has found a request's tool (and the caller may see
/// it). Telemetry puts the tool's name on a metric label for a request that
/// failed only when this is set: a `-32603` from a lookup that failed can
/// come back for any name, and a client's made-up names would each mint a
/// series. Clones share the one flag.
#[derive(Clone, Debug, Default)]
pub struct TargetFound(Arc<AtomicBool>);

impl TargetFound {
    /// Record that the target was found.
    pub fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether the target was found.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}
