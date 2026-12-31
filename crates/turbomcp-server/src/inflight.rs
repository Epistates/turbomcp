//! In-flight request registry: `notifications/cancelled` → token.
//!
//! Each request arriving with a scope (its session, else the
//! [`ConnectionId`](turbomcp_core::ConnectionId) its transport attached) is
//! registered here for the duration of its dispatch. A later
//! `notifications/cancelled` *from the same scope* fires the request's
//! [`CancellationToken`]; the dispatcher then drops the handler future and
//! suppresses the response (cancellation spec: "stop processing … not send a
//! response").
//!
//! Keys are `(scope, request id)`, so one client can never cancel another's
//! work: a connection is one client's, and a session is one client's too
//! (the transport admits a request on a session only for the caller that
//! owns it).
//!
//! The scope is the session when there is one because on Streamable HTTP
//! every POST is its own connection: a client's `notifications/cancelled`
//! arrives on a different POST than the request it names, and on the
//! `2025-*` wires a disconnect is not a cancellation, so the notification is
//! the only signal there is. Without a session (stdio, WebSocket, the
//! stateless wire) the scope is the connection.
//!
//! Size is bounded by the serve driver's `max_in_flight` semaphore per
//! connection (entries live exactly as long as their dispatch), so the
//! registry needs no cap of its own.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

use turbomcp_core::{CancellationToken, RequestId};

const SHARDS: usize = 16;

type Key = (Arc<str>, RequestId);

struct Entry {
    token: CancellationToken,
    /// Set to `true` when this entry was cancelled because its session was
    /// terminated (`cancel_scope`), as opposed to client `notifications/cancelled`.
    session_terminated: Arc<AtomicBool>,
}

/// Shared 16-way sharded map of currently-dispatching requests. One per
/// dispatcher; clones of the dispatcher share it via `Arc`.
pub(crate) struct InFlightRegistry {
    shards: [Mutex<HashMap<Key, Entry>>; SHARDS],
}

impl Default for InFlightRegistry {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::new(HashMap::new())),
        }
    }
}

/// Fast shard selector hashing both `scope` and `id` so concurrent callers
/// sharing one pipe or session spread evenly across all 16 shards.
fn shard_index(scope: &str, id: &RequestId) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in scope.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    match id {
        RequestId::Number(n) => {
            h ^= (*n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        RequestId::String(s) => {
            h ^= 0xff;
            for &b in s.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    ((h ^ (h >> 32)) as usize) & (SHARDS - 1)
}

impl InFlightRegistry {
    /// Track a request and hand back a guard that deregisters on drop (normal
    /// completion, cancellation, or panic alike). `None` when the scope
    /// already has a request in flight under `id`: "the request ID MUST NOT
    /// match the ID of any other request the sender has issued and not yet
    /// received a response for", and accepting it would let the second
    /// replace the first's cancellation and the first's guard remove the
    /// second's.
    pub(crate) fn register(
        self: &Arc<Self>,
        connection: &str,
        id: &RequestId,
        token: CancellationToken,
    ) -> Option<InFlightGuard> {
        let shard = shard_index(connection, id);
        let key: Key = (Arc::from(connection), id.clone());
        let session_terminated = Arc::new(AtomicBool::new(false));
        let mut map = self.shards[shard].lock();
        if map.contains_key(&key) {
            return None;
        }
        map.insert(
            key.clone(),
            Entry {
                token,
                session_terminated: Arc::clone(&session_terminated),
            },
        );
        Some(InFlightGuard {
            registry: Arc::clone(self),
            shard,
            key,
            session_terminated,
        })
    }

    /// Fire every token registered under `scope`: its session ended, and a
    /// call of a session that no longer exists has nobody to answer. On HTTP
    /// such a call may outlive its response (a disconnect doesn't cancel on
    /// the session wires), so this is what ends it. Marks each affected guard
    /// with `session_terminated = true` before cancelling so dispatch can
    /// distinguish session deletion from client `notifications/cancelled`.
    pub(crate) fn cancel_scope(&self, scope: &str) -> usize {
        let mut fired = 0;
        for shard in &self.shards {
            let map = shard.lock();
            for ((owner, _), entry) in map.iter() {
                if owner.as_ref() == scope {
                    entry.session_terminated.store(true, Ordering::Release);
                    entry.token.cancel();
                    fired += 1;
                }
            }
        }
        fired
    }

    /// Fire the token for `(connection, id)` if it is still in flight.
    /// Unknown ids are ignored per spec ("fire and forget").
    pub(crate) fn cancel(&self, connection: &str, id: &RequestId) -> bool {
        let shard = shard_index(connection, id);
        let key: Key = (Arc::from(connection), id.clone());
        let found = self.shards[shard]
            .lock()
            .get(&key)
            .map(|entry| entry.token.clone());
        match found {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().len()).sum()
    }
}

/// Removes its registration when dropped.
pub(crate) struct InFlightGuard {
    registry: Arc<InFlightRegistry>,
    shard: usize,
    key: Key,
    session_terminated: Arc<AtomicBool>,
}

impl InFlightGuard {
    /// Whether this request's cancellation was caused by its session being
    /// terminated (`cancel_scope`) rather than a client `notifications/cancelled`.
    pub(crate) fn is_session_terminated(&self) -> bool {
        self.session_terminated.load(Ordering::Acquire)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.registry.shards[self.shard].lock().remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_is_scoped_to_the_connection() {
        let reg = Arc::new(InFlightRegistry::default());
        let token_a = CancellationToken::new();
        let token_b = CancellationToken::new();
        let id = RequestId::from(7i64);
        let guard_a = reg.register("conn-a", &id, token_a.clone()).unwrap();
        let guard_b = reg.register("conn-b", &id, token_b.clone()).unwrap();

        // Same request id, different connection: only conn-a's token fires.
        assert!(reg.cancel("conn-a", &id));
        assert!(token_a.is_cancelled());
        assert!(!guard_a.is_session_terminated());
        assert!(!token_b.is_cancelled());
        assert!(!guard_b.is_session_terminated());
    }

    #[test]
    fn cancel_scope_marks_session_terminated_and_distinguishes_from_client_cancel() {
        let reg = Arc::new(InFlightRegistry::default());
        let mut guards = Vec::new();
        let mut tokens = Vec::new();
        for i in 0..32i64 {
            let tok = CancellationToken::new();
            let guard = reg
                .register("sess-1", &RequestId::from(i), tok.clone())
                .unwrap();
            guards.push(guard);
            tokens.push(tok);
        }
        let other_tok = CancellationToken::new();
        let other_guard = reg
            .register("sess-2", &RequestId::from(0i64), other_tok.clone())
            .unwrap();

        assert_eq!(reg.cancel_scope("sess-1"), 32);
        for (g, t) in guards.iter().zip(tokens.iter()) {
            assert!(t.is_cancelled());
            assert!(g.is_session_terminated());
        }
        assert!(!other_tok.is_cancelled());
        assert!(!other_guard.is_session_terminated());
    }

    #[test]
    fn guard_drop_deregisters_and_late_cancel_is_a_noop() {
        let reg = Arc::new(InFlightRegistry::default());
        let token = CancellationToken::new();
        let id = RequestId::from("r-1");
        let guard = reg.register("conn-1", &id, token.clone()).unwrap();
        assert_eq!(reg.len(), 1);
        assert!(
            reg.register("conn-1", &id, CancellationToken::new())
                .is_none(),
            "duplicate in-flight id must be rejected"
        );
        drop(guard);
        assert_eq!(reg.len(), 0);
        assert!(!reg.cancel("conn-1", &id), "late cancel is ignored");
        assert!(!token.is_cancelled());
    }
}
