//! Input bridging: an upstream's `elicitation/create`,
//! `sampling/createMessage` and `roots/list` asked of the downstream caller
//! whose call caused them, across delivery models.
//!
//! The upstream client attributes each request to the call it belongs to
//! (SEP-2260: on `2026-07-28` in the call's own result, on Streamable HTTP
//! when it comes on the call's own stream, by `related-task` for a task) and
//! hands it to that call's
//! [`Bridge`], which asks the downstream through the call's own
//! [`ClientHandle`]. Every pairing of revisions works:
//!
//! - **Downstream `2025-*`** (inline requests on its session): the bridge
//!   asks and waits, and the upstream gets the answer.
//! - **Downstream `2026-07-28`** (MRTR): asking aborts the downstream call
//!   with the question in its `InputRequiredResult`. The proxied call ends
//!   (which cancels the upstream request) and the downstream retries with
//!   the answer; the call runs again, the upstream asks the same question,
//!   and this time the bridge answers it at once. Questions are keyed by
//!   their content and order, so the retry finds its answer.
//!
//!   Replaying the call is correct only for an upstream that asks the same
//!   question each time and whose work before asking is safe to repeat. A
//!   question that changes between runs (a URL with a fresh state token, a
//!   message with a timestamp) is a new question, put to the caller again,
//!   never answered with what they said to another; past
//!   [`MAX_QUESTIONS`] in one call the bridge gives up.
//!
//! A request the upstream client can't attribute (several calls in flight
//! on a transport that doesn't say whose it is) is refused, never shown to
//! a caller it may not belong to.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use tokio::sync::Notify;
use turbomcp_client::{
    ClientError, ClientResult, ElicitationHandler, HandlerContext, RootsHandler, SamplingHandler,
    async_trait,
};
use turbomcp_core::{CancellationToken, JsonRpcError, McpError, ProtocolVersion};
use turbomcp_protocol::neutral;
use turbomcp_server::ClientHandle;

/// The most distinct questions one proxied call may ask (see
/// [`Bridge::key`]).
const MAX_QUESTIONS: usize = 16;

/// The most questions one proxied call may ask in all, counting repeats: an
/// upstream asking one question over and over is one distinct question.
const MAX_ASKS: u32 = 4 * MAX_QUESTIONS as u32;

/// Bounded grace for an MRTR-aborted inbound handler to observe cancellation
/// after [`Bridge::settle`] notifies the downstream call to end.
const SETTLE_ABORT_GRACE: Duration = Duration::from_secs(5);

/// Canonical RFC 8785 JSON + SHA-256 (truncated to 128 bits): stable across
/// Rust versions, replicas, and JSON map key orderings.
fn question_digest(kind: &str, question: &impl serde::Serialize) -> [u8; 16] {
    let canonical = serde_json_canonicalizer::to_vec(question)
        .or_else(|_| serde_json::to_vec(question))
        .unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update(b":");
    hasher.update(&canonical);
    let full = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

fn hex_16(bytes: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// The key of the next ask of `question`, counted in `asked` (see
/// [`Bridge::key`]).
fn next_key(
    asked: &mut HashMap<[u8; 16], u32>,
    kind: &str,
    question: &impl serde::Serialize,
) -> ClientResult<String> {
    let digest = question_digest(kind, question);
    let too_many = (!asked.contains_key(&digest) && asked.len() >= MAX_QUESTIONS)
        || asked.values().sum::<u32>() >= MAX_ASKS;
    if too_many {
        return Err(ClientError::Rpc(JsonRpcError {
            code: turbomcp_core::codes::INTERNAL_ERROR,
            message: format!(
                "the upstream asked more than {MAX_QUESTIONS} questions, or \
                 {MAX_ASKS} in all, in one call; giving up"
            ),
            data: None,
        }));
    }
    let n = asked.entry(digest).or_insert(0);
    *n += 1;
    Ok(format!("upstream.{kind}.{}.{n}", hex_16(&digest)))
}

/// Asks one downstream call's caller what its upstream asks.
#[derive(Clone)]
pub(crate) struct Bridge {
    inner: Arc<BridgeInner>,
}

struct BridgeInner {
    handle: ClientHandle,
    /// Fired when asking aborted the downstream call (MRTR).
    aborted: Notify,
    /// Cancelled when the forwarded call ends/drops, releasing any MRTR-parked
    /// inbound handler immediately.
    ended: CancellationToken,
    /// How many times each question has been asked in this execution.
    asked: Mutex<HashMap<[u8; 16], u32>>,
    /// The upstream connection's revision, to render errors for it.
    upstream_version: ProtocolVersion,
    /// Where an upstream's URL elicitations finish.
    completions: Completions,
    /// The upstream's name, put before the elicitations it sends.
    attribution: Option<Arc<str>>,
}

impl Bridge {
    pub(crate) fn new(
        handle: ClientHandle,
        upstream_version: ProtocolVersion,
        completions: Completions,
        attribution: Option<Arc<str>>,
    ) -> Self {
        Self {
            inner: Arc::new(BridgeInner {
                handle,
                aborted: Notify::new(),
                ended: CancellationToken::new(),
                asked: Mutex::new(HashMap::new()),
                upstream_version,
                completions,
                attribution,
            }),
        }
    }

    /// Signal that the forwarded call has ended so any MRTR-aborted inbound
    /// handler exits immediately rather than holding a client inbound slot.
    pub(crate) fn close(&self) {
        self.inner.ended.cancel();
    }

    /// Resolves once asking aborted the downstream call.
    pub(crate) async fn aborted(&self) {
        self.inner.aborted.notified().await;
    }

    /// The question's key: its kind, canonical RFC 8785 content, and how many
    /// times this execution asked it, identical on the downstream's retry.
    ///
    /// # Errors
    /// Past [`MAX_QUESTIONS`] distinct questions in one execution, or
    /// [`MAX_ASKS`] in all. A retry re-runs the upstream call, so an upstream
    /// that asks something new every run asks one more each round: this
    /// bounds the rounds, where a hostile or volatile upstream (a timestamp
    /// in its message) would otherwise keep the caller retrying forever.
    fn key(&self, kind: &str, question: &impl serde::Serialize) -> ClientResult<String> {
        next_key(&mut self.inner.asked.lock(), kind, question)
    }

    /// What asking the downstream came to, for the upstream: the answer, or
    /// (an MRTR abort) releasing the inbound slot once the proxied call ends
    /// or cancels (bounded so a stalled upstream can never leak slots).
    async fn settle<T>(
        &self,
        ctx: &HandlerContext,
        asked: Result<T, McpError>,
    ) -> Result<T, McpError> {
        match asked {
            Err(e) if e.is_input_required() => {
                self.inner.aborted.notify_one();
                tokio::select! {
                    () = ctx.cancellation.cancelled() => {}
                    () = self.inner.ended.cancelled() => {}
                    () = tokio::time::sleep(SETTLE_ABORT_GRACE) => {}
                }
                Err(e)
            }
            other => other,
        }
    }

    /// `message` as the caller sees it: named after its upstream when the
    /// gateway attributes questions.
    fn attributed(&self, message: String) -> String {
        match &self.inner.attribution {
            Some(upstream) => format!("{upstream}: {message}"),
            None => message,
        }
    }

    fn client_error(&self, error: &McpError) -> ClientError {
        ClientError::Rpc(error.to_jsonrpc_error(&self.inner.upstream_version))
    }
}

/// The caller's answer, or why there is none, as the upstream should hear
/// it: a caller that can't elicit (or a question that failed to reach it) is
/// a JSON-RPC error, which the upstream can tell from a user who cancelled.
#[async_trait]
impl ElicitationHandler for Bridge {
    async fn elicit(
        &self,
        ctx: &HandlerContext,
        request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        self.ask_form(ctx, request).await
    }

    fn supports_url_mode(&self) -> bool {
        true
    }

    async fn elicit_url(
        &self,
        ctx: &HandlerContext,
        request: neutral::ElicitUrlParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        self.ask_url(ctx, request).await
    }
}

impl Bridge {
    async fn ask_form(
        &self,
        ctx: &HandlerContext,
        mut request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        let canonical_elicit = serde_json::json!({
            "message": &request.message,
            "requestedSchema": &request.requested_schema,
        });
        let key = self.key("elicit", &canonical_elicit)?;
        request.message = self.attributed(request.message);
        let asked = self.inner.handle.elicit(&key, request).await;
        self.settle(ctx, asked)
            .await
            .map_err(|e| self.client_error(&e))
    }

    async fn ask_url(
        &self,
        ctx: &HandlerContext,
        mut request: neutral::ElicitUrlParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        // Keyed by the URL and the message: the caller's answer is consent to
        // visit that URL, and a retry that brings a different one (a fresh
        // state token, another page) asks the caller again rather than
        // replaying their consent onto a URL they never saw. The id is left
        // out: an upstream may mint a new one each run for the same URL.
        let key = self.key(
            "elicit_url",
            &serde_json::json!({ "url": &request.url, "message": &request.message }),
        )?;
        let elicitation_id = request.elicitation_id.clone();
        if let Some(id) = &elicitation_id {
            // Atomically bind `elicitation_id` exclusively to this caller:
            // refuse if an upstream attempts to collide with another caller's
            // in-flight ID.
            if !try_bind_completion(&self.inner.completions, id, self.inner.handle.clone()) {
                return Err(ClientError::Rpc(JsonRpcError {
                    code: turbomcp_core::codes::INVALID_PARAMS,
                    message: "duplicate in-flight elicitationId".into(),
                    data: None,
                }));
            }
        }
        request.message = self.attributed(request.message);
        let asked = self.inner.handle.elicit_url(&key, request).await;
        // Only an accepted URL flow goes on to finish out of band. Anything
        // else frees the id at once; that includes asking a `2026-07-28`
        // caller, which ends this run: the retry runs the call again, and an
        // upstream that reuses its id must not find it taken by this one.
        let accepted = matches!(&asked, Ok(o) if o.action == neutral::ElicitAction::Accept);
        if !accepted && let Some(id) = &elicitation_id {
            self.inner.completions.invalidate(id);
        }
        self.settle(ctx, asked)
            .await
            .map_err(|e| self.client_error(&e))
    }
}

#[async_trait]
impl SamplingHandler for Bridge {
    async fn create_message(
        &self,
        ctx: &HandlerContext,
        params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult> {
        let wire = params
            .to_wire(&ProtocolVersion::LATEST)
            .unwrap_or(serde_json::Value::Null);
        let key = self.key("sample", &wire)?;
        let asked = self.inner.handle.create_message(&key, params).await;
        self.settle(ctx, asked)
            .await
            .map_err(|e| self.client_error(&e))
    }

    fn capability(&self) -> neutral::SamplingCapability {
        full_sampling()
    }
}

#[async_trait]
impl RootsHandler for Bridge {
    async fn list_roots(&self, ctx: &HandlerContext) -> ClientResult<neutral::ListRootsResult> {
        let key = self.key("roots", &"roots/list")?;
        let asked = self.inner.handle.list_roots(&key).await;
        self.settle(ctx, asked)
            .await
            .map_err(|e| self.client_error(&e))
    }
}

/// Every sampling feature: what the downstream caller actually offers is
/// checked when the bridge asks it.
fn full_sampling() -> neutral::SamplingCapability {
    neutral::SamplingCapability::new()
        .with_context(true)
        .with_tools(true)
}

/// The URL elicitations in progress, by the upstream's elicitation id: where
/// its `notifications/elicitation/complete` goes. Outlives the call (the
/// flow finishes out of band), so bounded and expiring.
pub(crate) type Completions = moka::sync::Cache<String, ClientHandle>;

/// Atomically bind `id` exclusively in `completions`, returning `false` if
/// another caller already holds an in-flight entry for `id`.
fn try_bind_completion<V: Clone + Send + Sync + 'static>(
    completions: &moka::sync::Cache<String, V>,
    id: &str,
    value: V,
) -> bool {
    let mut inserted = false;
    completions
        .entry(id.to_owned())
        .and_compute_with(|existing| {
            if existing.is_some() {
                moka::ops::compute::Op::Nop
            } else {
                inserted = true;
                moka::ops::compute::Op::Put(value.clone())
            }
        });
    inserted
}

/// The completions registry for one upstream connection.
pub(crate) fn completions() -> Completions {
    moka::sync::Cache::builder()
        .max_capacity(10_000)
        .time_to_live(std::time::Duration::from_secs(60 * 60))
        .build()
}

/// The upstream client's own handlers: what declares the capabilities the
/// bridge answers for, what answers a request no call claims (a refusal,
/// never a guess), and where URL elicitations finish.
#[derive(Clone)]
pub(crate) struct UpstreamHandlers {
    pub(crate) completions: Completions,
}

fn unattributed() -> JsonRpcError {
    JsonRpcError {
        code: turbomcp_core::codes::INTERNAL_ERROR,
        message: "the proxy cannot tell which caller this request belongs to".into(),
        data: None,
    }
}

#[async_trait]
impl ElicitationHandler for UpstreamHandlers {
    /// No caller claims it: refused as such, not answered as a user's cancel.
    async fn elicit(
        &self,
        _ctx: &HandlerContext,
        _request: neutral::ElicitParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        tracing::warn!("refusing an upstream elicitation no caller claims");
        Err(ClientError::Rpc(unattributed()))
    }

    fn supports_url_mode(&self) -> bool {
        true
    }

    async fn elicit_url(
        &self,
        _ctx: &HandlerContext,
        _request: neutral::ElicitUrlParams,
    ) -> ClientResult<neutral::ElicitOutcome> {
        tracing::warn!("refusing an upstream URL elicitation no caller claims");
        Err(ClientError::Rpc(unattributed()))
    }

    async fn on_elicitation_complete(&self, elicitation_id: String) {
        if let Some(handle) = self.completions.remove(&elicitation_id) {
            handle.notify_elicitation_complete(&elicitation_id).await;
        }
    }
}

#[async_trait]
impl SamplingHandler for UpstreamHandlers {
    async fn create_message(
        &self,
        _ctx: &HandlerContext,
        _params: neutral::CreateMessageParams,
    ) -> ClientResult<neutral::CreateMessageResult> {
        Err(ClientError::Rpc(unattributed()))
    }

    fn capability(&self) -> neutral::SamplingCapability {
        full_sampling()
    }
}

#[async_trait]
impl RootsHandler for UpstreamHandlers {
    async fn list_roots(&self, _ctx: &HandlerContext) -> ClientResult<neutral::ListRootsResult> {
        Err(ClientError::Rpc(unattributed()))
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ASKS, MAX_QUESTIONS, next_key, question_digest};
    use serde_json::json;
    use std::collections::HashMap;

    /// Distinct questions are capped, and so are repeats of one: a URL
    /// elicitation is keyed by order alone.
    #[test]
    fn a_call_may_ask_only_so_much() {
        let mut asked = HashMap::new();
        for i in 0..MAX_QUESTIONS {
            next_key(&mut asked, "elicit", &i).unwrap();
        }
        assert!(next_key(&mut asked, "elicit", &MAX_QUESTIONS).is_err());
        assert!(
            next_key(&mut asked, "elicit", &0).is_ok(),
            "a repeat is not new"
        );

        let mut asked = HashMap::new();
        for _ in 0..MAX_ASKS {
            next_key(&mut asked, "elicit_url", &serde_json::Value::Null).unwrap();
        }
        assert!(next_key(&mut asked, "elicit_url", &serde_json::Value::Null).is_err());
    }

    /// A URL elicitation's answer is consent to that URL: another URL is
    /// another question, whatever its order.
    #[test]
    fn a_url_question_is_keyed_by_its_url() {
        let url = |u: &str| json!({ "url": u, "message": "Sign in" });
        let mut first = HashMap::new();
        let mut retry = HashMap::new();
        let a = next_key(
            &mut first,
            "elicit_url",
            &url("https://a.example/x?state=1"),
        )
        .unwrap();
        let same = next_key(
            &mut retry,
            "elicit_url",
            &url("https://a.example/x?state=1"),
        )
        .unwrap();
        let mut other = HashMap::new();
        let b = next_key(
            &mut other,
            "elicit_url",
            &url("https://a.example/x?state=2"),
        )
        .unwrap();
        assert_eq!(a, same);
        assert_ne!(a, b);
    }

    /// RFC 8785 canonical JSON + SHA-256 produces identical digests regardless
    /// of JSON object property insertion order.
    #[test]
    fn question_keys_are_canonical_across_key_orders() {
        let a = json!({"b": 2, "a": 1, "nested": {"y": true, "x": false}});
        let b = json!({"nested": {"x": false, "y": true}, "a": 1, "b": 2});
        assert_eq!(question_digest("elicit", &a), question_digest("elicit", &b));
        assert_ne!(
            question_digest("elicit", &a),
            question_digest("sample", &a),
            "domain separation by kind"
        );
    }

    #[tokio::test]
    async fn concurrent_url_elicitations_bind_id_exclusively() {
        use super::try_bind_completion;
        use std::sync::Arc;

        let reg: moka::sync::Cache<String, usize> =
            moka::sync::Cache::builder().max_capacity(100).build();
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut tasks = Vec::new();
        for caller in 0..8usize {
            let reg = reg.clone();
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                (caller, try_bind_completion(&reg, "shared-eid", caller))
            }));
        }
        let mut winners = Vec::new();
        for task in tasks {
            let (caller, won) = task.await.unwrap();
            if won {
                winners.push(caller);
            }
        }
        assert_eq!(winners.len(), 1, "exactly one caller must bind the id");
        assert_eq!(reg.get("shared-eid"), Some(winners[0]));
        reg.invalidate("shared-eid");
        assert!(try_bind_completion(&reg, "shared-eid", 99));
        assert_eq!(reg.get("shared-eid"), Some(99));
    }
}
