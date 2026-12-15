//! MRTR coordinator + [`ClientHandle`] (SEP-2322).
//!
//! On the draft, server→client interaction (elicitation, sampling, roots) is
//! *not* a separate request: the handler records what it needs, aborts with
//! the [`McpErrorKind::InputRequired`](turbomcp_core::McpErrorKind::InputRequired) sentinel, and the dispatcher answers an
//! `InputRequiredResult`. The client gathers responses and **re-issues the
//! original request from the top** with `inputResponses` (+ the echoed
//! `requestState`); on re-execution the handle finds the cached response and
//! returns it inline. Handlers must therefore keep elicit keys stable and any
//! pre-elicit side effects idempotent.
//!
//! `requestState` is the handler's opaque resume blob. It round-trips through
//! the client, so it is attacker-controlled input (mrtr spec MUST) and
//! readable by the client unless protected: outbound state is sealed with
//! XChaCha20-Poly1305, and the sealed payload binds a digest of the
//! originating request, the authenticated principal (a state minted for one
//! subject can't be replayed by another), and an expiry; inbound state that
//! fails any check is rejected with `-32602` before the handler runs. The key
//! defaults to a per-dispatcher secret; multi-replica deployments share keys,
//! and rotate them, via
//! [`ServerBuilder::with_state_keys`](crate::ServerBuilder::with_state_keys).
//! A state is accepted as often as it comes back until it expires, so a
//! retry is idempotent; a server that must act on a state at most once
//! registers a [`RequestStateRedeemer`] via
//! [`ServerBuilder::with_request_state_redeemer`](crate::ServerBuilder::with_request_state_redeemer).
//!
//! On `2025-11-25` the same handle calls go out as **inline bidirectional
//! requests**: a real `elicitation/create` (etc.) JSON-RPC request is written
//! to the session's server→client channel and the handler blocks until the
//! client's response routes back through [`PendingRequests`]. No re-execution
//! happens on this path — handlers written for MRTR re-entry work unchanged.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::{Aead as _, KeyInit as _, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use turbomcp_core::{
    JsonRpcRequest, JsonRpcResponse, McpError, McpResult, ProtocolVersion, RequestId,
};
use turbomcp_protocol::methods::request;
use turbomcp_protocol::neutral;

use crate::subscriptions::Route;

/// Default cap on the serialized `requestState` payload. Every answer collected
/// so far rides the state into the next round, and one sampling answer alone
/// can run to tens of kilobytes, so the cap has to hold a whole conversation.
pub(crate) const DEFAULT_STATE_BYTES: usize = 256 * 1024;
/// Default for how long an issued `requestState` stays redeemable: the
/// replay bound the mrtr spec asks for. At most once is opt-in, through a
/// [`RequestStateRedeemer`].
pub(crate) const DEFAULT_STATE_TTL: Duration = Duration::from_secs(10 * 60);

mod handle;
mod pending;
mod redeem;
mod sealer;

pub use handle::ClientHandle;
pub(crate) use pending::{PendingGuard, PendingRequests, PendingScope};
pub use redeem::{LocalRedeemer, RequestStateRedeemer};
pub(crate) use sealer::{StateSealer, rejected_state};

/// What a typed elicitation ([`ClientHandle::elicit_as`]) came to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Elicited<T> {
    /// The user submitted the form; here is what they entered.
    Accepted(T),
    /// The user explicitly declined.
    Declined,
    /// The user dismissed the form without choosing.
    Cancelled,
}

impl<T> Elicited<T> {
    /// The answer, if the user gave one.
    pub fn accepted(self) -> Option<T> {
        match self {
            Self::Accepted(answer) => Some(answer),
            _ => None,
        }
    }
}

/// `T`'s schema in the shape an elicitation form takes: subschemas inlined
/// (a form has no `$ref`), the generator's bookkeeping (`$schema`, `title`)
/// dropped, and an `Option<…>` field collapsed to its type (it is optional
/// by being absent from `required`, and a form field has one type).
fn form_schema<T: schemars::JsonSchema>() -> Value {
    let generator = schemars::generate::SchemaSettings::draft2020_12()
        .with(|s| s.inline_subschemas = true)
        .into_generator();
    let mut schema = generator.into_root_schema_for::<T>().to_value();
    if let Some(root) = schema.as_object_mut() {
        root.remove("$schema");
        root.remove("title");
        if let Some(Value::Object(properties)) = root.get_mut("properties") {
            for property in properties.values_mut() {
                collapse_nullable(property);
            }
        }
    }
    schema
}

/// `{"type": ["T", "null"]}` → `{"type": "T"}` (and `null` out of its
/// `enum`), and an `anyOf` of one schema and `{"type": "null"}` → that
/// schema; a number's `format`
/// (`uint32`, …) dropped, which a form's number field doesn't have.
fn collapse_nullable(property: &mut Value) {
    let Some(map) = property.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(types)) = map.get("type") {
        let non_null: Vec<Value> = types.iter().filter(|t| *t != "null").cloned().collect();
        if let [only] = non_null.as_slice() {
            map.insert("type".into(), only.clone());
        }
    }
    if let Some(Value::Array(options)) = map.get("anyOf") {
        let non_null: Vec<&Value> = options
            .iter()
            .filter(|o| o.get("type").and_then(Value::as_str) != Some("null"))
            .collect();
        if non_null.len() == 1
            && non_null.len() < options.len()
            && let Some(inner) = non_null[0].as_object().cloned()
        {
            map.remove("anyOf");
            for (key, value) in inner {
                map.entry(key).or_insert(value);
            }
        }
    }
    // An optional enum lists `null` among its options; a form's options are
    // the values a user can pick.
    if let Some(Value::Array(options)) = map.get_mut("enum") {
        options.retain(|o| !o.is_null());
    }
    if matches!(
        map.get("type").and_then(Value::as_str),
        Some("integer" | "number")
    ) {
        map.remove("format");
    }
}

#[cfg(test)]
mod tests;
