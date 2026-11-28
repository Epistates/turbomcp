use super::*;

// ---- pending server→client requests (legacy inline bidi) -----------------------

/// Routes inbound client→server *responses* back to the handler awaiting
/// them. Keys are server-minted uuid request ids, so entries are unguessable
/// and can't collide with client-issued ids; the guard removes its entry when
/// the awaiting handler finishes (or is dropped by cancellation).
pub(crate) struct PendingRequests {
    map: Mutex<HashMap<RequestId, PendingEntry>>,
    /// How long an inline request waits for the client's response before the
    /// handler fails with a timeout (`ServerConfig::with_inline_request_timeout`).
    pub(super) timeout: Duration,
}

impl Default for PendingRequests {
    fn default() -> Self {
        Self::with_timeout(crate::config::DEFAULT_INLINE_REQUEST_TIMEOUT)
    }
}

/// Who is permitted to answer a pending server→client request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingScope {
    /// Any response arriving on this session id or connection id.
    Stream(String),
    /// Any response arriving from this authenticated principal (`Identity::principal_key`).
    Principal(String),
    /// Only unauthenticated responses (when a task has no principal or session).
    Anonymous,
    /// Unscoped (unit tests only).
    #[cfg(test)]
    Any,
}

impl PendingScope {
    fn admits(&self, from: &[&str], principal: Option<&str>) -> bool {
        match self {
            Self::Stream(s) => from.contains(&s.as_str()),
            Self::Principal(p) => principal == Some(p.as_str()),
            Self::Anonymous => principal.is_none(),
            #[cfg(test)]
            Self::Any => true,
        }
    }
}

/// A pending request's answer scope and the handler awaiting its response.
type PendingEntry = (PendingScope, oneshot::Sender<JsonRpcResponse>);

impl PendingRequests {
    pub(crate) fn with_timeout(timeout: Duration) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            timeout,
        }
    }

    /// Await the response to server→client request `id`, bounded to `scope`;
    /// the guard forgets it when dropped.
    pub(crate) fn register(
        self: &Arc<Self>,
        id: RequestId,
        scope: PendingScope,
    ) -> (oneshot::Receiver<JsonRpcResponse>, PendingGuard) {
        let (tx, rx) = oneshot::channel();
        self.map.lock().insert(id.clone(), (scope, tx));
        (
            rx,
            PendingGuard {
                pending: Arc::clone(self),
                id,
            },
        )
    }

    /// Deliver a client response, arriving from the session or connection
    /// `from` (and authenticated `principal`, if any), to its awaiting handler.
    /// `false` if nothing was waiting (late, duplicate, unsolicited) or the
    /// request went to someone else: ids are unguessable, but one leaked
    /// through a log or a shared proxy must not let another client answer a
    /// different user's elicitation.
    pub(crate) fn complete_for(
        &self,
        response: JsonRpcResponse,
        from: &[&str],
        principal: Option<&str>,
    ) -> bool {
        // An id-less error answers a frame the client couldn't read; there is
        // no request of ours to hand it to.
        let Some(id) = &response.id else {
            return false;
        };
        let sender = {
            let mut map = self.map.lock();
            let ours = map
                .get(id)
                .is_some_and(|(scope, _)| scope.admits(from, principal));
            if !ours {
                return false;
            }
            map.remove(id)
        };
        match sender {
            Some((_, tx)) => tx.send(response).is_ok(),
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn complete(&self, response: JsonRpcResponse, from: &[&str]) -> bool {
        self.complete_for(response, from, None)
    }
}

#[cfg(test)]
impl PendingRequests {
    /// [`complete`](Self::complete) from wherever the request went (tests of
    /// what happens after delivery).
    pub(crate) fn complete_unscoped(&self, response: JsonRpcResponse) -> bool {
        let Some(scope) = response
            .id
            .as_ref()
            .and_then(|id| self.map.lock().get(id).map(|(scope, _)| scope.clone()))
        else {
            return false;
        };
        let (from, principal): (Vec<&str>, Option<&str>) = match &scope {
            PendingScope::Stream(s) => (vec![s.as_str()], None),
            PendingScope::Principal(p) => (Vec::new(), Some(p.as_str())),
            PendingScope::Anonymous | PendingScope::Any => (Vec::new(), None),
        };
        self.complete_for(response, &from, principal)
    }
}

pub(crate) struct PendingGuard {
    pending: Arc<PendingRequests>,
    id: RequestId,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.map.lock().remove(&self.id);
    }
}
