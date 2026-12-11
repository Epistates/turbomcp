//! HTTP's answer to a [`KeyedBudget`] refusal.
//!
//! The budgets themselves live in `turbomcp-service`: connections, streams,
//! detached streams, WebSocket connections and requests in flight all use
//! one [`KeyedBudget`] with one meaning of "per client". This module only
//! turns a refusal into the response the endpoint owes: `503` when the
//! endpoint is full, `429` when this caller is.

use axum::response::Response;
use turbomcp_service::{BudgetExceeded, BudgetSlot, KeyedBudget, RateKey};

use super::reject::{service_unavailable, too_many_for_client};

/// A place held in one of the endpoint's budgets.
pub(super) type StreamSlot = BudgetSlot<RateKey>;

/// Take a place for `client` in `budget`, or the response refusing it.
pub(super) fn admit(
    budget: &KeyedBudget<RateKey>,
    client: RateKey,
    what: &'static str,
) -> Result<StreamSlot, Box<Response>> {
    budget.try_admit(client).map_err(|exceeded| match exceeded {
        BudgetExceeded::Global => Box::new(service_unavailable(&format!(
            "too many {what} on this endpoint"
        ))),
        BudgetExceeded::PerKey => Box::new(too_many_for_client(what)),
    })
}

/// Take one caller's share of a budget whose global place the request
/// already holds (the request admission pool).
pub(super) fn charge(
    budget: &KeyedBudget<RateKey>,
    client: RateKey,
    what: &'static str,
) -> Result<StreamSlot, Box<Response>> {
    budget.charge(client).map_err(|exceeded| match exceeded {
        BudgetExceeded::Global => Box::new(service_unavailable(&format!(
            "too many {what} on this endpoint"
        ))),
        BudgetExceeded::PerKey => Box::new(too_many_for_client(what)),
    })
}
