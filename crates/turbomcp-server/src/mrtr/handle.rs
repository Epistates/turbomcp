use super::*;

// ---- the coordinator -------------------------------------------------------------

/// How this request's [`ClientHandle`] reaches the client.
enum HandleMode {
    /// Draft path: record requests, abort, answer `InputRequiredResult`.
    Mrtr,
    /// Legacy path: inline bidirectional requests over the session's
    /// server→client channel.
    Bidi { pending: Arc<PendingRequests> },
    /// Taskified call: requests are published to the task (`input_required`
    /// with the request outstanding) through its [`TaskLink`](crate::TaskLink)
    /// and the handler awaits the answer — the client's `tasks/update` on
    /// `2026-07-28` (SEP-2663 in-execution input), its response to the
    /// request the server relays on `2025-11-25`. The slot is late-bound —
    /// filled only if the call actually becomes a task; a call that ran
    /// synchronously never gets one and fails as unavailable.
    TaskMediated { slot: crate::task_handle::TaskSlot },
    /// No client-interaction channel on this path (reason in the error).
    Unavailable(&'static str),
}

struct Inner {
    mode: HandleMode,
    /// The revision this session negotiated.
    ///
    /// [`HandleMode`] is not a substitute: `Bidi` covers `2025-11-25` *and*
    /// `2025-06-18`, which differ on what a server→client request may carry.
    /// Without this the older wire silently received `2025-11-25` shapes.
    version: ProtocolVersion,
    /// Where this request's server→client messages go: its own stream, then
    /// (legacy only) the session's `GET` stream. Also how the initiating
    /// client is addressed for out-of-band notifications, the elicitation
    /// spec's MUST ("only ... the client that initiated").
    route: Route,
    /// The client's declared capabilities (gates which input requests may be
    /// sent — SEP-2322 MUST). `None` = nothing declared.
    client_capabilities: Option<Arc<Value>>,
    /// `inputResponses` carried by this (retry) request.
    responses: BTreeMap<String, Value>,
    /// Keys carried forward from a server-verified `requestState`.
    carried: BTreeSet<String>,
    /// Keys from `responses` actually consumed by the handler during this turn.
    /// Only consumed (or previously verified) keys are sealed into outbound
    /// `requestState`, dropping any unsolicited attacker-injected entries.
    used: Mutex<BTreeSet<String>>,
    /// Input requests recorded by the handler this execution (key → wire
    /// request object).
    collected: Mutex<BTreeMap<String, Value>>,
    /// Verified inbound `requestState` data.
    state_in: Option<Value>,
    /// Handler-stored outbound state (signed at result assembly).
    state_out: Mutex<Option<Value>>,
    /// Set when this handle raised the MRTR abort. The dispatcher answers
    /// `InputRequiredResult` from this, not from the error the handler
    /// returned, which may have been wrapped along the way.
    aborted: AtomicBool,
    /// When set, reusing an elicit `key` with a different request shape in one
    /// execution is a hard error instead of a warning (opt-in idempotency lint).
    strict_keys: bool,
    /// A deferred call's task (`#[tool(task, defer_task)]`): once filled,
    /// input requests go through the task, as on a task-mediated handle,
    /// since the request that could carry an `InputRequiredResult` has
    /// already been answered with `CreateTaskResult`.
    until_task: OnceLock<crate::task_handle::TaskSlot>,
}

/// A handler's channel to the client, present only on the MRTR-capable
/// contexts (`tools/call`, `prompts/get`, `resources/read` — SEP-2322).
///
/// On the draft, `elicit` either returns the cached response from the retry
/// request or aborts the handler (via `?`) so the dispatcher can answer
/// `InputRequiredResult` — see the module docs for the re-execution contract.
/// On `2025-11-25` the same calls go out as inline bidirectional requests.
#[derive(Clone)]
pub struct ClientHandle {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHandle").finish_non_exhaustive()
    }
}

impl ClientHandle {
    /// A handle with no client channel; every interaction fails with `reason`.
    pub(crate) fn unavailable(reason: &'static str) -> Self {
        Self {
            inner: Arc::new(Inner {
                mode: HandleMode::Unavailable(reason),
                // Nothing is ever rendered on this handle; every call fails
                // before it reaches a wire.
                version: ProtocolVersion::LATEST,
                route: Route::default(),
                client_capabilities: None,
                responses: BTreeMap::new(),
                carried: BTreeSet::new(),
                used: Mutex::new(BTreeSet::new()),
                collected: Mutex::new(BTreeMap::new()),
                aborted: AtomicBool::new(false),
                state_in: None,
                state_out: Mutex::new(None),
                strict_keys: false,
                until_task: OnceLock::new(),
            }),
        }
    }

    /// A draft-path MRTR handle for one request (re)execution.
    pub(crate) fn mrtr(
        route: Route,
        client_capabilities: Option<Arc<Value>>,
        responses: BTreeMap<String, Value>,
        state_in: Option<Value>,
        strict_keys: bool,
    ) -> Self {
        // A retry carries only the answers to the round that just finished, so
        // the framework carries the earlier ones forward inside the signed
        // state. Without that, a handler asking two questions in sequence
        // would re-ask the first one on every round and never finish — the
        // client is not required to accumulate, and SEP-2322's conformance
        // scenario proves it does not.
        let (handler_state, carried) = StateEnvelope::split(state_in);
        let carried_keys: BTreeSet<String> = carried.keys().cloned().collect();
        let mut merged = carried;
        // This round's answers win: a client re-sending a key is answering
        // again, not replaying.
        merged.extend(responses);
        Self {
            inner: Arc::new(Inner {
                mode: HandleMode::Mrtr,
                // MRTR is the 2026-07-28 delivery model and no other.
                version: ProtocolVersion::V2026_07_28,
                route,
                client_capabilities,
                responses: merged,
                carried: carried_keys,
                used: Mutex::new(BTreeSet::new()),
                collected: Mutex::new(BTreeMap::new()),
                aborted: AtomicBool::new(false),
                // Resume state lives until replaced or cleared, like the
                // answers beside it. Starting each round empty dropped it the
                // first round a handler read it without storing it again, so
                // "store once, load on retry" lost its state by round three.
                state_out: Mutex::new(handler_state.clone()),
                state_in: handler_state,
                strict_keys,
                until_task: OnceLock::new(),
            }),
        }
    }

    /// This MRTR handle, switching to `slot`'s task once a deferred call
    /// becomes one (`ctx.task.start()`).
    pub(crate) fn until_task(self, slot: crate::task_handle::TaskSlot) -> Self {
        let _ = self.inner.until_task.set(slot);
        self
    }

    /// The task this deferred call became, once it has.
    fn started_task(&self) -> Option<&crate::TaskLink> {
        self.inner.until_task.get().and_then(|slot| slot.get())
    }

    /// A task-mediated handle for a call that runs, or may run, as a task:
    /// its input requests are published to the task through `slot`, which
    /// whoever creates the task fills before the work starts. On `2026-07-28`
    /// the client answers them with `tasks/update` (SEP-2663 in-execution
    /// input); on `2025-11-25` the server relays them to the client itself
    /// (tasks.mdx §Input Required Status). `version` is the wire the requests
    /// are shaped for.
    pub(crate) fn task_mediated(
        client_capabilities: Option<Arc<Value>>,
        slot: crate::task_handle::TaskSlot,
        version: ProtocolVersion,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                mode: HandleMode::TaskMediated { slot },
                version,
                route: Route::default(),
                client_capabilities,
                responses: BTreeMap::new(),
                carried: BTreeSet::new(),
                used: Mutex::new(BTreeSet::new()),
                collected: Mutex::new(BTreeMap::new()),
                aborted: AtomicBool::new(false),
                state_in: None,
                state_out: Mutex::new(None),
                strict_keys: false,
                until_task: OnceLock::new(),
            }),
        }
    }

    /// A legacy-path inline-bidi handle bound to one session, on `version`
    /// (`2025-11-25` or `2025-06-18` — the two differ in what a server→client
    /// request may carry, so the handle has to know which).
    pub(crate) fn bidi(
        route: Route,
        pending: Arc<PendingRequests>,
        client_capabilities: Option<Arc<Value>>,
        version: ProtocolVersion,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                mode: HandleMode::Bidi { pending },
                version,
                route,
                client_capabilities,
                responses: BTreeMap::new(),
                carried: BTreeSet::new(),
                used: Mutex::new(BTreeSet::new()),
                collected: Mutex::new(BTreeMap::new()),
                aborted: AtomicBool::new(false),
                state_in: None,
                state_out: Mutex::new(None),
                strict_keys: false,
                until_task: OnceLock::new(),
            }),
        }
    }

    /// Ask the user for structured input (form-mode elicitation).
    ///
    /// `key` is this elicitation's stable identity across re-executions —
    /// reuse the same key for the same question or the cached response won't
    /// be found on retry. (On the legacy inline-bidi path the key is unused
    /// on the wire but keeps handler code version-portable.)
    ///
    /// # Errors
    /// The client not declaring the capability, the client failing to answer,
    /// an answer that doesn't match the schema, or (on `2026-07-28`) the
    /// input-required abort, which the handler passes on with `?`.
    pub async fn elicit(
        &self,
        key: &str,
        params: neutral::ElicitParams,
    ) -> McpResult<neutral::ElicitOutcome> {
        self.prepare_elicit(&params)?;
        let raw = self
            .obtain(
                key,
                self.form_capability(),
                elicit_request_value(&params, &self.inner.version),
            )
            .await?;
        checked_outcome(&params, &raw)
    }

    /// Ask the user for a `T`, with a form generated from `T`'s schema, and
    /// parse the answer into it: what [`elicit`](Self::elicit) does with a
    /// hand-written schema and a JSON read-back.
    ///
    /// ```
    /// # use turbomcp_server::{CallToolContext, Elicited, McpResult};
    /// # async fn book(ctx: &CallToolContext) -> McpResult<()> {
    /// #[derive(serde::Deserialize, schemars::JsonSchema)]
    /// struct Booking {
    ///     /// Check-in date.
    ///     date: String,
    ///     nights: u32,
    /// }
    ///
    /// match ctx.client.elicit_as::<Booking>("booking", "Book a room").await? {
    ///     Elicited::Accepted(booking) => { /* … */ }
    ///     Elicited::Declined | Elicited::Cancelled => { /* … */ }
    ///     _ => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// `T` must be a flat struct of the form subset's fields: strings (with
    /// `format` for email, URI, date), numbers, booleans, string enums, and
    /// multi-selects of a string enum. `Option<…>` fields are optional.
    ///
    /// # Errors
    /// As [`elicit`](Self::elicit), plus a `T` whose schema a form can't
    /// render (an invalid-params error naming the field), and an accepted
    /// answer that doesn't parse into `T`.
    pub async fn elicit_as<T>(
        &self,
        key: &str,
        message: impl Into<String>,
    ) -> McpResult<Elicited<T>>
    where
        T: serde::de::DeserializeOwned + schemars::JsonSchema,
    {
        let params = neutral::ElicitParams::new(message, form_schema::<T>());
        let outcome = self.elicit(key, params).await?;
        Ok(match outcome.action {
            neutral::ElicitAction::Accept => {
                let answer =
                    serde_json::from_value(Value::Object(outcome.content)).map_err(|e| {
                        McpError::internal(format!("the elicited answer doesn't fit the form: {e}"))
                    })?;
                Elicited::Accepted(answer)
            }
            neutral::ElicitAction::Decline => Elicited::Declined,
            neutral::ElicitAction::Cancel => Elicited::Cancelled,
        })
    }

    /// Whether this client can answer [`elicit`](Self::elicit) and
    /// [`elicit_as`](Self::elicit_as): it declared form-mode elicitation.
    ///
    /// The same test those calls apply, so `true` means they won't be refused
    /// for want of the capability. That test has a version rule a raw read of
    /// the capabilities would miss: on `2025-06-18`, and from a `2025-11-25`
    /// client that names no modes, bare `elicitation` means forms; a client
    /// that names its modes must name `form`.
    ///
    /// Ask before deciding whether to ask the user at all — to fall back to a
    /// safe default, or to refuse a destructive operation that needs a
    /// confirmation the client can't show:
    ///
    /// ```
    /// # use turbomcp_server::{CallToolContext, McpError, McpResult};
    /// # async fn delete(ctx: &CallToolContext) -> McpResult<String> {
    /// if !ctx.client.can_elicit() {
    ///     return Err(McpError::invalid_params(
    ///         "deleting needs a confirmation this client can't show; pass `confirm: true`",
    ///     ));
    /// }
    /// # Ok(String::new()) }
    /// ```
    #[must_use]
    pub fn can_elicit(&self) -> bool {
        self.declares(self.form_capability())
    }

    /// Whether this client can answer [`elicit_url`](Self::elicit_url): it
    /// declared URL-mode elicitation (`elicitation.url`).
    #[must_use]
    pub fn can_elicit_url(&self) -> bool {
        self.declares("elicitation.url")
    }

    /// Whether this client can answer a plain
    /// [`create_message`](Self::create_message): it declared `sampling`. A
    /// request that offers the model tools also needs `sampling.tools`, and
    /// one that asks for context `sampling.context`; test those with
    /// [`declares`](Self::declares).
    #[must_use]
    pub fn can_create_message(&self) -> bool {
        self.declares("sampling")
    }

    /// Whether this client can answer [`list_roots`](Self::list_roots): it
    /// declared `roots`.
    #[must_use]
    pub fn can_list_roots(&self) -> bool {
        self.declares("roots")
    }

    /// Whether this client declared `capability`, a dotted path into its
    /// capabilities (`sampling.tools`, `elicitation.url`). `false` on a
    /// handle with no client behind it.
    ///
    /// This is the literal test. For form elicitation, whose meaning depends
    /// on the revision, use [`can_elicit`](Self::can_elicit).
    #[must_use]
    pub fn declares(&self, capability: &str) -> bool {
        !matches!(self.inner.mode, HandleMode::Unavailable(_))
            && self.inner.client_capabilities.as_ref().is_some_and(|caps| {
                capability
                    .split('.')
                    .try_fold(&**caps, |node, segment| node.get(segment))
                    .is_some()
            })
    }

    /// Which capability a *form*-mode elicitation needs from this client.
    ///
    /// "Clients declaring the `elicitation` capability MUST support at least
    /// one mode (`form` or `url`)", so a client may legally declare
    /// `{"elicitation": {"url": {}}}` and render no forms at all — and sending
    /// it one strands the user exactly as an undeclared capability would.
    ///
    /// But `2025-06-18` has no sub-capabilities: there, bare `elicitation` has
    /// to keep meaning "I can render a form" or every client on that revision
    /// breaks. So does a `2025-11-25` client that declared `{}` and named no
    /// mode — it has said nothing to contradict. The sub-capability is
    /// required only of a client that *did* name its modes and left `form` out.
    fn form_capability(&self) -> &'static str {
        if matches!(self.inner.version, ProtocolVersion::V2025_06_18) {
            return "elicitation";
        }
        let named_modes = self
            .inner
            .client_capabilities
            .as_ref()
            .and_then(|caps| caps.get("elicitation"))
            .and_then(Value::as_object)
            .is_some_and(|modes| !modes.is_empty());
        if named_modes {
            "elicitation.form"
        } else {
            "elicitation"
        }
    }

    /// Ask the user to visit a URL (URL-mode elicitation, draft `mode: "url"`).
    ///
    /// The client presents `params.message` and directs the user to `params.url`
    /// (e.g. an OAuth consent page); the returned
    /// [`ElicitOutcome`](neutral::ElicitOutcome) carries the
    /// user's [`ElicitAction`](neutral::ElicitAction) with no form content. Uses
    /// the same `key` retry semantics as [`elicit`](Self::elicit).
    ///
    /// # Errors
    /// An invalid URL, the client not declaring URL mode, or as
    /// [`elicit`](Self::elicit).
    pub async fn elicit_url(
        &self,
        key: &str,
        params: neutral::ElicitUrlParams,
    ) -> McpResult<neutral::ElicitOutcome> {
        // "The `url` parameter MUST contain a valid URL." Checked with a real
        // parser rather than a prefix test: the client is about to put this in
        // front of a user, and a relative or malformed one resolves against
        // whatever the client's UI happens to be.
        let url = fluent_uri::Uri::parse(params.url.as_str()).map_err(|e| {
            McpError::invalid_params(format!("elicitation url `{}`: {e}", params.url))
        })?;
        let scheme = url.scheme().as_str();
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
            return Err(McpError::invalid_params(format!(
                "elicitation url `{}` has scheme `{scheme}`; a user is being sent there, \
                 so it must be http or https",
                params.url,
            )));
        }
        if url.authority().is_none_or(|a| a.host().is_empty()) {
            return Err(McpError::invalid_params(format!(
                "elicitation url `{}` names no host",
                params.url
            )));
        }
        // `elicitationId` is `2025-11-25`-only. The 2026-07-28 RC had briefly
        // made it required on URL-mode requests; the frozen spec removed it
        // again, together with `notifications/elicitation/complete`, so the
        // draft wire must not carry it. Mint one only where it belongs, if the
        // handler didn't set it.
        let elicitation_id = self.wire_carries_elicitation_id().then(|| {
            params
                .elicitation_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        });
        // URL mode is its own declaration: a form-only client has nowhere to
        // send the user. Form mode is gated too, but more loosely — see
        // [`form_capability`](Self::form_capability) for why bare `elicitation`
        // still means "I render forms".
        let raw = self
            .obtain(
                key,
                "elicitation.url",
                elicit_url_request_value(&params, elicitation_id),
            )
            .await?;
        parse_elicit_outcome(&raw)
    }

    /// Tell the client that the out-of-band interaction started by a URL-mode
    /// [`elicit_url`](Self::elicit_url) finished
    /// (`notifications/elicitation/complete`), so it can retry the request or
    /// update its UI without waiting on the user.
    ///
    /// Optional by spec (a MAY), and delivered only to the client that
    /// initiated the elicitation — `elicitation_id` must be the id that
    /// request carried, so set one explicitly with
    /// [`ElicitUrlParams::with_elicitation_id`](neutral::ElicitUrlParams::with_elicitation_id)
    /// when you intend to notify (an id minted for you is never surfaced).
    ///
    /// **`2025-11-25` only.** The frozen `2026-07-28` deleted this
    /// notification along with `elicitationId`, so on a draft handle this is a
    /// no-op returning `false` rather than a notification the client's schema
    /// does not define.
    ///
    /// Best-effort otherwise: `false` if the initiating connection is already
    /// gone (the client's own retry controls cover that case — the spec
    /// requires them).
    pub async fn notify_elicitation_complete(&self, elicitation_id: &str) -> bool {
        if !self.wire_carries_elicitation_id() {
            return false;
        }
        let Some(writer) = self.inner.route.peer() else {
            return false;
        };
        let note = turbomcp_core::JsonRpcNotification::new(
            turbomcp_protocol::methods::notification::ELICITATION_COMPLETE,
            Some(json!({ "elicitationId": elicitation_id })),
        );
        writer.send(note.into()).await.is_ok()
    }

    /// Whether this handle's wire defines URL-elicitation correlation:
    /// `elicitationId` on the request and the paired
    /// `notifications/elicitation/complete`.
    ///
    /// Only `2025-11-25` does. The frozen `2026-07-28` schema has neither field
    /// nor notification (the RC briefly had both) and `2025-06-18` predates
    /// URL-mode elicitation entirely, so sending either anywhere else would be
    /// inventing protocol.
    fn wire_carries_elicitation_id(&self) -> bool {
        matches!(self.inner.version, ProtocolVersion::V2025_11_25)
    }

    /// Ask for several inputs in **one** round trip: all missing
    /// requests are packaged into a single `InputRequiredResult` instead of
    /// one abort per `elicit` call. Outcomes are returned in request order.
    /// (On the legacy inline-bidi path this degrades to sequential requests.)
    ///
    /// # Errors
    /// As [`elicit`](Self::elicit).
    pub async fn elicit_all(
        &self,
        requests: Vec<(&str, neutral::ElicitParams)>,
    ) -> McpResult<Vec<neutral::ElicitOutcome>> {
        self.require_capability(self.form_capability())?;
        if matches!(
            self.inner.mode,
            HandleMode::Bidi { .. } | HandleMode::TaskMediated { .. }
        ) || self.started_task().is_some()
        {
            // Both delivery modes resolve each request individually (no
            // batched abort), so run them in order.
            let mut outcomes = Vec::with_capacity(requests.len());
            for (key, params) in requests {
                outcomes.push(self.elicit(key, params).await?);
            }
            return Ok(outcomes);
        }
        // The same checks `elicit` makes: on this path the requests go out
        // batched in `inputRequests`, and an unrenderable form used to reach
        // the client here while the identical call failed cleanly elsewhere.
        for (_, params) in &requests {
            self.prepare_elicit(params)?;
        }
        if requests
            .iter()
            .all(|(key, _)| self.inner.responses.contains_key(*key))
        {
            {
                let mut used = self.inner.used.lock();
                for (key, _) in &requests {
                    used.insert((*key).to_owned());
                }
            }
            return requests
                .iter()
                .map(|(key, params)| checked_outcome(params, &self.inner.responses[*key]))
                .collect();
        }
        {
            let mut used = self.inner.used.lock();
            for (key, _) in &requests {
                if self.inner.responses.contains_key(*key) {
                    used.insert((*key).to_owned());
                }
            }
        }
        for (key, params) in &requests {
            if !self.inner.responses.contains_key(*key) {
                self.record(key, elicit_request_value(params, &self.inner.version))?;
            }
        }
        Err(self.abort())
    }

    /// Ask the client to sample its LLM (`sampling/createMessage`).
    ///
    /// The conversation is rendered for *this session's* revision: `2025-06-18`
    /// has no multi-block messages and no agentic sampling, so a request that
    /// needs either is refused here rather than being truncated into something
    /// the model would answer wrongly.
    ///
    /// `2026-07-28` deprecates sampling (SEP-2577); on `2025-06-18` and
    /// `2025-11-25` it is a first-class feature, so this carries no
    /// `#[deprecated]` mark, which would warn every server that uses it on the
    /// revisions where it isn't.
    ///
    /// # Errors
    /// A conversation this revision can't carry, the client not declaring
    /// `sampling`, or as [`elicit`](Self::elicit).
    pub async fn create_message(
        &self,
        key: &str,
        params: neutral::CreateMessageParams,
    ) -> McpResult<neutral::CreateMessageResult> {
        // "Servers MUST NOT send tool-enabled sampling requests to Clients
        // that have not declared support for tool use via the `sampling.tools`
        // capability" (2026-07-28 client/sampling.mdx, same on 2025-11-25).
        // `includeContext` is the same shape of promise: undeclared, the spec
        // says send only `none`. Which capability this request needs is a
        // property of the request, so it is read off the params rather than
        // fixed at the call site.
        // A request can need both; each is its own promise. The narrowest one
        // gates the delivery below, and the other is checked here first.
        if params.uses_tools() && params.uses_context() {
            self.require_capability("sampling.context")?;
        }
        let capability = if params.uses_tools() {
            "sampling.tools"
        } else if params.uses_context() {
            "sampling.context"
        } else {
            "sampling"
        };
        let wire = params.to_wire(&self.inner.version).map_err(sampling_err)?;
        let raw = self
            .request_raw(key, request::SAMPLING_CREATE_MESSAGE, capability, wire)
            .await?;
        neutral::CreateMessageResult::from_wire(&raw).map_err(|e| {
            McpError::invalid_params(format!("invalid sampling/createMessage result: {e}"))
        })
    }

    /// Ask the client for its filesystem roots (`roots/list`).
    ///
    /// Entries whose `uri` is not a `file://` URI are dropped: the spec makes
    /// that scheme a MUST, and a handler that trusted an arbitrary scheme here
    /// would be reading whatever the client named.
    ///
    /// # Errors
    /// As [`elicit`](Self::elicit): the client not declaring `roots`, the
    /// client failing to answer, or (on `2026-07-28`) the input-required abort.
    ///
    /// Deprecated by `2026-07-28` (SEP-2577), first-class before it; like
    /// [`create_message`](Self::create_message), it carries no `#[deprecated]`.
    pub async fn list_roots(&self, key: &str) -> McpResult<neutral::ListRootsResult> {
        let raw = self
            .request_raw(key, request::ROOTS_LIST, "roots", json!({}))
            .await?;
        Ok(neutral::ListRootsResult::from_wire(&raw))
    }

    /// Stash typed resume state for every later round of this request, until
    /// it is replaced or [cleared](Self::clear_state). It is sealed into the
    /// result's `requestState` (XChaCha20-Poly1305, bound to this request),
    /// so the client can neither read nor alter it, and each retry's opened
    /// copy is readable via [`ClientHandle::load_state`].
    ///
    /// # Errors
    /// `value` failing to serialize.
    ///
    /// # Panics
    /// If another thread panicked while holding this handle's state.
    pub fn store_state<T: Serialize>(&self, value: &T) -> McpResult<()> {
        let value = serde_json::to_value(value)
            .map_err(|e| McpError::internal(format!("serialize state: {e}")))?;
        *self.inner.state_out.lock() = Some(value);
        Ok(())
    }

    /// Drop the stored resume state, so later rounds see none.
    ///
    /// # Panics
    /// If another thread panicked while holding this handle's state.
    pub fn clear_state(&self) {
        *self.inner.state_out.lock() = None;
    }

    /// The verified `requestState` data from the retry request, if any.
    ///
    /// # Errors
    /// The stored state failing to deserialize as `T`.
    pub fn load_state<T: DeserializeOwned>(&self) -> McpResult<Option<T>> {
        match &self.inner.state_in {
            None | Some(Value::Null) => Ok(None),
            Some(v) => serde_json::from_value(v.clone())
                .map(Some)
                .map_err(|e| McpError::invalid_params(format!("request state shape: {e}"))),
        }
    }

    // ---- internals ---------------------------------------------------------

    /// What every form elicitation checks before it goes out: the schema is in
    /// the form subset this session's revision can render.
    fn prepare_elicit(&self, params: &neutral::ElicitParams) -> McpResult<()> {
        params.validate_for(&self.inner.version)
    }

    /// Whether the client declared `capability`, which may be a dotted path
    /// into a sub-capability (`elicitation.url`, `sampling.tools`).
    ///
    /// Testing only the top-level key was not enough. `elicitation` and
    /// `sampling` each carry sub-objects that say *which* variant the client
    /// can service — a client declaring `elicitation.form` and nothing else
    /// renders a form and cannot open a consent page — and sending the variant
    /// it did not declare strands the interaction exactly as sending an
    /// undeclared capability would.
    fn require_capability(&self, capability: &str) -> McpResult<()> {
        if let HandleMode::Unavailable(reason) = self.inner.mode {
            return Err(McpError::internal(reason));
        }
        if self.declares(capability) {
            Ok(())
        } else {
            // SEP-2322: MUST NOT send input requests the client didn't
            // declare. This is a protocol-level refusal, not a tool failure —
            // the call was never valid to make — so it carries
            // `MissingRequiredCapability` (`-32021`) and propagates past the
            // `is_error` conversion, naming the capability so the client can
            // re-declare and retry.
            Err(McpError::missing_required_capability(capability))
        }
    }

    async fn request_raw(
        &self,
        key: &str,
        method: &str,
        capability: &str,
        params: Value,
    ) -> McpResult<Value> {
        self.obtain(
            key,
            capability,
            json!({ "method": method, "params": params }),
        )
        .await
    }

    /// Get the client's answer for one input request, by whichever delivery
    /// the mode prescribes: cached-response-or-abort (MRTR) or a blocking
    /// inline request (bidi).
    async fn obtain(&self, key: &str, capability: &str, request: Value) -> McpResult<Value> {
        self.require_capability(capability)?;
        match &self.inner.mode {
            HandleMode::Mrtr => {
                if let Some(link) = self.started_task() {
                    return link.request_input(key, request).await;
                }
                if let Some(raw) = self.inner.responses.get(key) {
                    self.inner.used.lock().insert(key.to_owned());
                    return Ok(raw.clone());
                }
                self.record(key, request)?;
                Err(self.abort())
            }
            HandleMode::Bidi { pending } => {
                send_and_await(&self.inner.route, pending, request, &self.inner.version).await
            }
            // Taskified call: publish to the task and await `tasks/update`.
            HandleMode::TaskMediated { slot } => match slot.get() {
                Some(link) => link.request_input(key, request).await,
                None => Err(McpError::internal(
                    "client input is unavailable: the call was offered for task \
                     augmentation but never became a task",
                )),
            },
            // `require_capability` already rejected this mode.
            HandleMode::Unavailable(reason) => Err(McpError::internal(*reason)),
        }
    }

    /// Record an input request under `key`. Reusing a key with a different
    /// request shape in one execution is a warning by default, or a hard error
    /// when strict keys are enabled.
    fn record(&self, key: &str, request: Value) -> McpResult<()> {
        let mut collected = self.inner.collected.lock();
        if let Some(previous) = collected.get(key)
            && previous != &request
        {
            if self.inner.strict_keys {
                return Err(McpError::invalid_params(format!(
                    "elicit key `{key}` re-used with a different request shape"
                )));
            }
            tracing::warn!(key, "elicit key re-used with a different request shape");
        }
        collected.insert(key.to_owned(), request);
        Ok(())
    }

    /// Raise the MRTR abort: the sentinel to carry out through `?`, and the
    /// flag that says it happened whatever becomes of the sentinel.
    fn abort(&self) -> McpError {
        self.inner.aborted.store(true, Ordering::Release);
        McpError::input_required()
    }

    /// Whether this handle raised the MRTR abort this execution.
    pub(crate) fn aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::Acquire)
    }

    /// The recorded input requests (dispatcher: `InputRequiredResult` assembly).
    pub(crate) fn collected(&self) -> BTreeMap<String, Value> {
        self.inner.collected.lock().clone()
    }

    /// The state to sign into this turn's `requestState`: the handler's own
    /// value plus every answer known so far.
    ///
    /// `None` only when there is genuinely nothing to carry — the handler
    /// stored nothing and no question has been answered yet — so a first-round
    /// abort with no stored state still emits just `inputRequests`, as before.
    pub(crate) fn state_out(&self) -> Option<Value> {
        let handler = self.inner.state_out.lock().clone();
        let used = self.inner.used.lock();
        let retained: BTreeMap<String, Value> = self
            .inner
            .responses
            .iter()
            .filter(|(k, _)| self.inner.carried.contains(*k) || used.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        StateEnvelope::join(handler, &retained)
    }
}

/// How MRTR state is packed into the opaque, signed `requestState`.
///
/// Two things share it: whatever the handler stored via
/// [`ClientHandle::store_state`], and the answers already collected in earlier
/// rounds. They are kept in separate slots so a handler's own state shape is
/// never disturbed by the bookkeeping, and [`ClientHandle::load_state`] still
/// sees exactly what it stored.
///
/// The blob is opaque to clients (they echo it back verbatim), so its shape is
/// not wire-visible; state minted before this envelope existed still loads,
/// since anything that isn't a tagged envelope is read as bare handler state.
struct StateEnvelope;

impl StateEnvelope {
    /// Marks an object as an envelope rather than bare handler state.
    const TAG: &'static str = "io.turbomcp/mrtr";
    const HANDLER: &'static str = "state";
    const ANSWERS: &'static str = "answers";

    /// Split verified inbound state into (handler state, carried answers).
    fn split(state_in: Option<Value>) -> (Option<Value>, BTreeMap<String, Value>) {
        let Some(value) = state_in else {
            return (None, BTreeMap::new());
        };
        let is_envelope = value
            .get(Self::TAG)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !is_envelope {
            return (Some(value), BTreeMap::new());
        }
        let answers = value
            .get(Self::ANSWERS)
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        (value.get(Self::HANDLER).cloned(), answers)
    }

    /// Pack handler state and answers back together, or `None` if both empty.
    fn join(handler: Option<Value>, answers: &BTreeMap<String, Value>) -> Option<Value> {
        if handler.is_none() && answers.is_empty() {
            return None;
        }
        let mut envelope = serde_json::Map::new();
        envelope.insert(Self::TAG.to_owned(), Value::Bool(true));
        if let Some(handler) = handler {
            envelope.insert(Self::HANDLER.to_owned(), handler);
        }
        if !answers.is_empty() {
            envelope.insert(
                Self::ANSWERS.to_owned(),
                Value::Object(
                    answers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                ),
            );
        }
        Some(Value::Object(envelope))
    }
}

/// Send one inline bidi request on the originating request's server→client
/// channel (the request's own stream first, then the session `GET` stream;
/// see [`Route`]) and block until the client's response routes back (or
/// `ServerConfig::with_inline_request_timeout`).
async fn send_and_await(
    route: &Route,
    pending: &Arc<PendingRequests>,
    request: Value,
    version: &ProtocolVersion,
) -> McpResult<Value> {
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut params = request.get("params").cloned();

    // A uuid id can't collide with client-issued ids and can't be guessed.
    let id = RequestId::from(format!("srv-{}", uuid::Uuid::new_v4()));
    let scope = match route.scope() {
        Some(s) => PendingScope::Stream(s),
        None => PendingScope::Anonymous,
    };
    let (rx, _guard) = pending.register(id.clone(), scope);

    let writer = route.peer().ok_or_else(|| {
        McpError::transport(
            "no server→client channel for this session (open the GET stream or keep the pipe alive)",
        )
    })?;
    // Watched from here until the client answers; dropped unanswered (the
    // handler cancelled), the observer hears that too.
    let scope = writer.observe(Some(&id), &method, &mut params);
    let ended = |scope: Option<Box<dyn turbomcp_service::PeerScope>>,
                 outcome: Result<&Value, &McpError>| {
        if let Some(scope) = scope {
            scope.finish(outcome);
        }
    };
    if writer
        .send(JsonRpcRequest::new(id.clone(), method, params).into())
        .await
        .is_err()
    {
        let error = McpError::transport("server→client channel closed");
        ended(scope, Err(&error));
        return Err(error);
    }

    // A person may be answering: that time isn't the handler's.
    let waiting = route.waiting_on_client();
    let answered = tokio::time::timeout(pending.timeout, rx).await;
    drop(waiting);
    let response = match answered {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) => {
            let error = McpError::transport("server→client request dropped");
            ended(scope, Err(&error));
            return Err(error);
        }
        Err(_) => {
            // "When the request has not received a success or error response
            // within the timeout period, the sender SHOULD issue a
            // cancellation notification for that request" (lifecycle,
            // Timeouts), so the client can take down a question it may
            // still be showing.
            let cancelled = turbomcp_core::JsonRpcNotification::new(
                turbomcp_protocol::methods::notification::CANCELLED,
                Some(json!({ "requestId": id, "reason": "timed out" })),
            );
            // Non-blocking: a peer that stopped reading must not block timeout
            // cleanup forever.
            let _ = writer.offer(cancelled.into());
            let error = McpError::timeout("client did not answer the input request in time");
            ended(scope, Err(&error));
            return Err(error);
        }
    };
    match (response.result, response.error) {
        (Some(result), None) => {
            ended(scope, Ok(&result));
            Ok(result)
        }
        // The client's own error, as it sent it, for the handler to act on.
        (_, Some(e)) => {
            ended(scope, Err(&McpError::rpc(e.code, e.message.clone())));
            Err(McpError::from_jsonrpc(&e, version))
        }
        _ => {
            let error = McpError::internal("client answered input request with an empty response");
            ended(scope, Err(&error));
            Err(error)
        }
    }
}

/// A conversation this session's wire cannot carry is the handler's mistake
/// rather than the client's, so it surfaces with the reason spelled out instead
/// of a truncated request the model would answer wrongly.
fn sampling_err(e: neutral::SamplingError) -> McpError {
    McpError::invalid_params(format!("sampling/createMessage: {e}"))
}

fn elicit_request_value(params: &neutral::ElicitParams, version: &ProtocolVersion) -> Value {
    let mut wire = json!({
        "message": params.message,
        "requestedSchema": params.requested_schema,
    });
    // `2025-06-18` predates elicitation modes: its request is just a message
    // and a schema, and a strict client of it would refuse an unknown `mode`.
    if *version != ProtocolVersion::V2025_06_18 {
        wire["mode"] = json!("form");
    }
    json!({ "method": request::ELICITATION_CREATE, "params": wire })
}

/// The wire `InputRequest` object for a URL-mode elicitation. `elicitation_id`
/// is `Some` only on `2025-11-25`, the one wire that defines `elicitationId`
/// (see [`ClientHandle::wire_carries_elicitation_id`]).
pub(super) fn elicit_url_request_value(
    params: &neutral::ElicitUrlParams,
    elicitation_id: Option<String>,
) -> Value {
    let mut wire = json!({
        "mode": "url",
        "message": params.message,
        "url": params.url,
    });
    if let Some(id) = elicitation_id {
        wire["elicitationId"] = Value::String(id);
    }
    json!({
        "method": request::ELICITATION_CREATE,
        "params": wire,
    })
}

/// The client's answer to a form elicitation, checked against what was asked.
///
/// "Servers SHOULD validate received data matches the requested schema"
/// (elicitation.mdx §Form Mode Security, 2025-11-25 and 2026-07-28; 2025-06-18
/// says both parties SHOULD). An accepted form is entirely client-supplied,
/// and on MRTR it is whatever the client put in `inputResponses`; without this,
/// every handler would have to re-validate by hand, or forget to.
fn checked_outcome(
    params: &neutral::ElicitParams,
    raw: &Value,
) -> McpResult<neutral::ElicitOutcome> {
    let outcome = parse_elicit_outcome(raw)?;
    #[cfg(feature = "schema-validation")]
    if outcome.accepted() {
        let validator = jsonschema::validator_for(&params.requested_schema)
            .map_err(|e| McpError::internal(format!("invalid requestedSchema: {e}")))?;
        let content = Value::Object(outcome.content.clone());
        if let Err(e) = validator.validate(&content) {
            return Err(McpError::invalid_params(format!(
                "the client's answer does not match the requested schema: {e}"
            )));
        }
    }
    #[cfg(not(feature = "schema-validation"))]
    let _ = params;
    Ok(outcome)
}

pub(super) fn parse_elicit_outcome(raw: &Value) -> McpResult<neutral::ElicitOutcome> {
    neutral::ElicitOutcome::from_wire(raw)
}
