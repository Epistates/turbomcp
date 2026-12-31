use super::*;

impl Client {
    // ---- subscriptions ------------------------------------------------------

    /// Open a notification subscription (`subscriptions/listen`, `2026-07-28`).
    ///
    /// This is how a `2026-07-28` client receives server→client notifications
    /// at all: that revision replaced both `resources/subscribe` and the HTTP
    /// GET stream with long-lived subscriptions. The returned [`Subscription`]
    /// carries this subscription's notifications and no other's (several may
    /// run at once), says how it ended, and cancels it when dropped.
    ///
    /// [`Subscription::accepted`] is the filter the server actually **agreed**
    /// to, which may be narrower than what you asked for (a server with no
    /// prompts drops `promptsListChanged`). Check it rather than assuming.
    ///
    /// Older revisions don't have it; use
    /// [`subscribe_resource`](Self::subscribe_resource) there instead.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] before `2026-07-28`; otherwise propagates
    /// RPC failures, and [`ClientError::Timeout`] if neither an
    /// acknowledgement nor an error arrives within the request timeout.
    pub async fn listen(&self, filter: neutral::SubscriptionFilter) -> ClientResult<Subscription> {
        self.require_stateless(
            request::SUBSCRIPTIONS_LISTEN,
            "use `subscribe_resource`, and list-changed notifications arrive unasked",
        )?;
        let extension_notifications = filter.extension_notifications.clone();
        let wire: v0728::SubscriptionFilter = filter.into();
        let wire = serde_json::to_value(wire).map_err(|e| ClientError::Decode(e.to_string()))?;
        let mut notifications = extension_notifications;
        if let Some(core) = wire.as_object() {
            for (name, value) in core {
                notifications.insert(name.clone(), value.clone());
            }
        }
        let mut params = Map::new();
        params.insert("notifications".into(), Value::Object(notifications));
        let mut facts = Extensions::new();
        self.stamp_version(&mut params, &mut facts);
        // The subscription's id is its listen request's, and its notifications
        // may follow the acknowledgement before this call returns: route them
        // before the request goes out.
        let id = self.conn.mint_id();
        let route = self.conn.subscriptions().register(id.clone());
        // Answered by the acknowledgement (only a failure answers in band).
        let ack = self
            .conn
            .request_as(
                id.clone(),
                request::SUBSCRIPTIONS_LISTEN,
                Some(Value::Object(params)),
                facts,
                Wait::default(),
            )
            .await?;
        let accepted = match ack.get("notifications") {
            Some(raw) => match crate::error::decode::<v0728::SubscriptionFilter>(raw.clone()) {
                Ok(filter) => {
                    let mut accepted: neutral::SubscriptionFilter = filter.into();
                    // The core wire type has no extension fields. Keep the
                    // extension-owned filters the server acknowledged (for
                    // example `eventsListChanged`) instead of dropping them.
                    if let Some(raw) = raw.as_object() {
                        for (name, value) in raw {
                            if !matches!(
                                name.as_str(),
                                "toolsListChanged"
                                    | "resourcesListChanged"
                                    | "promptsListChanged"
                                    | "resourceSubscriptions"
                            ) {
                                accepted
                                    .extension_notifications
                                    .insert(name.clone(), value.clone());
                            }
                        }
                    }
                    accepted
                }
                // The acknowledgement opened the subscription on the server,
                // and no handle will exist to end it: end it here.
                Err(e) => {
                    self.conn
                        .cancel_on_wire(&id, "the acknowledgement did not decode");
                    return Err(e);
                }
            },
            None => neutral::SubscriptionFilter::default(),
        };
        Ok(Subscription::new(id, accepted, route, self.conn.clone()))
    }

    /// Subscribe to updates for one resource (`resources/subscribe`,
    /// `2025-11-25`).
    ///
    /// `notifications/resources/updated` for `uri` then arrive at
    /// [`NotificationHandler::on_notification`]. The draft dropped this method in
    /// favor of [`listen`](Self::listen) with
    /// [`SubscriptionFilter::with_resource`](neutral::SubscriptionFilter::with_resource),
    /// and this refuses locally there.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] on `2026-07-28`, or
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `resources.subscribe`; otherwise propagates RPC failures.
    pub async fn subscribe_resource(&self, uri: impl Into<String>) -> ClientResult<()> {
        self.require_stateful(request::RESOURCES_SUBSCRIBE, LISTEN_INSTEAD)?;
        self.require_server_capability("resources.subscribe", request::RESOURCES_SUBSCRIBE)?;
        let mut params = Map::new();
        params.insert("uri".into(), json!(uri.into()));
        let v = self
            .versioned_request(request::RESOURCES_SUBSCRIBE, params)
            .await?;
        self.expect_empty_result(request::RESOURCES_SUBSCRIBE, v)
    }

    /// Drop a [`subscribe_resource`](Self::subscribe_resource) subscription
    /// (`resources/unsubscribe`, `2025-11-25`).
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] on `2026-07-28`, or
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `resources.subscribe`; otherwise propagates RPC failures.
    pub async fn unsubscribe_resource(&self, uri: impl Into<String>) -> ClientResult<()> {
        self.require_stateful(request::RESOURCES_UNSUBSCRIBE, LISTEN_INSTEAD)?;
        self.require_server_capability("resources.subscribe", request::RESOURCES_UNSUBSCRIBE)?;
        let mut params = Map::new();
        params.insert("uri".into(), json!(uri.into()));
        let v = self
            .versioned_request(request::RESOURCES_UNSUBSCRIBE, params)
            .await?;
        self.expect_empty_result(request::RESOURCES_UNSUBSCRIBE, v)
    }

    // ---- logging ------------------------------------------------------------

    /// Set the minimum severity of `notifications/message` the server sends
    /// (`logging/setLevel`, `2025-11-25`).
    ///
    /// Until a client calls this the server sends no log messages at all, so
    /// on `2025-11-25` this is the opt-in for server logging; messages arrive
    /// at [`NotificationHandler::on_log_message`]. `2026-07-28` replaced the
    /// RPC with a per-request level, which
    /// [`ClientBuilder::with_log_level`] sets on every revision.
    ///
    /// `2026-07-28` deprecates logging (SEP-2577); on the stateful revisions
    /// it is first-class, so this carries no `#[deprecated]` mark, which would
    /// warn every client using it where it isn't.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] on `2026-07-28`, or
    /// [`ClientError::CapabilityMissing`] if the server never declared
    /// `logging`; otherwise propagates RPC failures.
    pub async fn set_level(&self, level: LogLevel) -> ClientResult<()> {
        self.require_stateful(
            request::LOGGING_SET_LEVEL,
            "set the level per request with `ClientBuilder::with_log_level`",
        )?;
        self.require_server_capability("logging", request::LOGGING_SET_LEVEL)?;
        let mut params = Map::new();
        params.insert("level".into(), json!(level));
        let v = self
            .versioned_request(request::LOGGING_SET_LEVEL, params)
            .await?;
        self.expect_empty_result(request::LOGGING_SET_LEVEL, v)
    }

    /// Tell the server this client's root list changed
    /// (`notifications/roots/list_changed`).
    ///
    /// Call this whenever the set of roots a
    /// [`RootsHandler`](crate::RootsHandler) would return changes — the server
    /// re-reads them with `roots/list` when it cares. Only meaningful if that
    /// handler reports [`list_changed`](crate::RootsHandler::list_changed),
    /// since a server told otherwise will not have stopped polling.
    ///
    /// `2026-07-28` dropped the `roots.listChanged` capability, so this is a
    /// no-op there rather than a frame the peer has no rule for.
    ///
    /// # Errors
    /// [`ClientError::Closed`] if the connection is gone.
    pub async fn notify_roots_changed(&self) -> ClientResult<()> {
        if matches!(self.version, ProtocolVersion::V2026_07_28) {
            return Ok(());
        }
        self.conn
            .notify(notification::ROOTS_LIST_CHANGED, None)
            .await
    }

    /// A task's current state (`tasks/get`, on either revision): on
    /// `2026-07-28` with what its status calls for inlined (`input_requests`
    /// while `input_required`, `result` once `completed`, `error` once
    /// `failed`).
    ///
    /// # Errors
    /// Propagates RPC failures (`-32602` for an unknown task), and
    /// [`ClientError::Decode`] for a task that isn't one.
    pub async fn task_get(&self, task_id: &str) -> ClientResult<TaskInfo> {
        TaskInfo::from_wire(&self.task_get_raw(task_id).await?)
    }

    pub(super) async fn task_get_raw(&self, task_id: &str) -> ClientResult<Value> {
        let mut params = Map::new();
        params.insert("taskId".into(), json!(task_id));
        self.versioned_request(request::TASKS_GET, params).await
    }

    /// Answer a task's outstanding `inputRequests` (`tasks/update`). Each key
    /// must name a currently-outstanding request from `tasks/get`; the server
    /// ignores unknown/already-answered keys and accepts partial sets.
    ///
    /// `2026-07-28` (SEP-2663) only: on `2025-11-25` the server delivers a
    /// task's input requests over the ordinary server→client channel instead.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] before `2026-07-28`; otherwise propagates
    /// RPC failures (`-32602` for an unknown task).
    pub async fn task_update(
        &self,
        task_id: &str,
        input_responses: Map<String, Value>,
    ) -> ClientResult<Value> {
        self.require_stateless(
            request::TASKS_UPDATE,
            "input for a task arrives as an ordinary server request there",
        )?;
        let mut params = Map::new();
        params.insert("taskId".into(), json!(task_id));
        params.insert("inputResponses".into(), Value::Object(input_responses));
        self.versioned_request(request::TASKS_UPDATE, params).await
    }

    /// Request cooperative cancellation of a task (`tasks/cancel`). The ack is
    /// eventually consistent — the task MAY still finish, and client-side task
    /// state can be dropped immediately after this returns.
    ///
    /// # Errors
    /// Propagates RPC failures (`-32602` for an unknown task).
    pub async fn task_cancel(&self, task_id: &str) -> ClientResult<()> {
        let mut params = Map::new();
        params.insert("taskId".into(), json!(task_id));
        let v = self
            .versioned_request(request::TASKS_CANCEL, params)
            .await?;
        // On `2025-11-25`, `CancelTaskResult` returns the cancelled Task
        // object (`taskId`, `status`, ...); on `2026-07-28`, `tasks/cancel`
        // returns an empty result (`{ "resultType": "complete" }`).
        if !self.version.is_stateless() && v.get("taskId").is_some() {
            TaskInfo::from_wire(&v).map(drop)
        } else {
            self.expect_empty_result(request::TASKS_CANCEL, v)
        }
    }

    /// Validate that an empty-result RPC (`ping`, `resources/subscribe`,
    /// `resources/unsubscribe`, `logging/setLevel`, `2026-07-28` `tasks/cancel`)
    /// returned a JSON object carrying no unexpected payload fields beyond
    /// `_meta` and `resultType`.
    pub(super) fn expect_empty_result(&self, method: &str, value: Value) -> ClientResult<()> {
        let Value::Object(map) = value else {
            return Err(ClientError::Decode(format!(
                "`{method}` result must be an object, not {}",
                json_kind(&value)
            )));
        };
        if let Some(meta) = map.get("_meta")
            && !meta.is_object()
        {
            return Err(ClientError::Decode(format!(
                "`{method}` result `_meta` must be an object, not {}",
                json_kind(meta)
            )));
        }
        for key in map.keys() {
            if key != "_meta" && key != "resultType" {
                return Err(ClientError::Decode(format!(
                    "`{method}` expected an empty result object, found unexpected field `{key}`"
                )));
            }
        }
        Ok(())
    }

    /// Enumerate this session's tasks (`tasks/list`), one page at a time.
    ///
    /// `2025-11-25` only: the `2026-07-28` Tasks
    /// extension removed enumeration, so a task is reachable only through
    /// the handle its creator was given. Use
    /// [`list_all_tasks`](Self::list_all_tasks) unless you are driving the
    /// cursor yourself.
    ///
    /// # Errors
    /// [`ClientError::Unsupported`] on `2026-07-28`; otherwise propagates RPC
    /// failures (`-32601` if the server has no Tasks support).
    pub async fn task_list(&self, cursor: Option<&str>) -> ClientResult<TaskPage> {
        self.require_stateful(
            request::TASKS_LIST,
            "keep the task ids your calls were handed",
        )?;
        let page = self
            .versioned_request(request::TASKS_LIST, list_params(cursor))
            .await?;
        let tasks = page
            .get("tasks")
            .and_then(Value::as_array)
            .map(|tasks| tasks.iter().map(TaskInfo::from_wire).collect())
            .transpose()?
            .unwrap_or_default();
        Ok(TaskPage {
            tasks,
            next_cursor: page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// Every task in this session, following pagination to the last page.
    ///
    /// # Errors
    /// Propagates RPC failures, and rejects a server whose cursor doesn't
    /// advance (see [`list_all_tools`](Self::list_all_tools)).
    pub async fn list_all_tasks(&self) -> ClientResult<Vec<TaskInfo>> {
        self.collect_pages(request::TASKS_LIST, |cursor| async move {
            let page = self.task_list(cursor.as_deref()).await?;
            Ok((page.tasks, page.next_cursor))
        })
        .await
    }

    /// Drive a `CreateTaskResult` to its terminal state (SEP-2663): poll
    /// `tasks/get` at the server's suggested interval, answer `input_required`
    /// requests through the registered handlers (deduplicating keys across
    /// polls, per spec) via `tasks/update`, and return the task's final
    /// `result` value. A `failed` task surfaces its JSON-RPC error; a
    /// `cancelled` task is a protocol error; a finite `ttlMs` acts as the
    /// spec's polling backstop. With `cancel_on_drop`, giving up on it
    /// (dropping the future, a failing input handler, the TTL) sends
    /// `tasks/cancel`.
    pub(super) async fn drive_task(
        &self,
        mut current: Value,
        cancel_on_drop: bool,
        input: Option<&ClientHandlers>,
    ) -> ClientResult<Value> {
        let task_id = current
            .get("taskId")
            .and_then(Value::as_str)
            .ok_or_else(|| ClientError::Decode("CreateTaskResult without a taskId".into()))?
            .to_owned();
        let mut guard = CancelTaskOnDrop::new(self, &task_id);
        if !cancel_on_drop {
            guard.disarm();
        }
        // TTL backstop (spec: the client MAY consider the task unusable after
        // `createdAt + ttlMs`). Measured from when we first saw it — at or
        // after `createdAt`, so never stricter than the spec allows — and
        // from each poll's TTL, which "MAY change over the lifetime of a
        // task". `null` ⇒ poll indefinitely.
        let first_seen = std::time::Instant::now();
        let mut ttl = None;
        let mut answered: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            match current.get("status").and_then(Value::as_str) {
                Some("completed") => {
                    guard.disarm();
                    return current.get("result").cloned().ok_or_else(|| {
                        ClientError::Decode("completed task without a result".into())
                    });
                }
                Some("failed") => {
                    guard.disarm();
                    let err = current.get("error");
                    return Err(ClientError::Rpc(turbomcp_core::JsonRpcError {
                        code: err
                            .and_then(|e| e.get("code"))
                            .and_then(value_as_i64)
                            .and_then(|c| i32::try_from(c).ok())
                            .unwrap_or(turbomcp_core::codes::INTERNAL_ERROR),
                        message: err
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("task failed")
                            .to_owned(),
                        data: err.and_then(|e| e.get("data")).cloned(),
                    }));
                }
                Some("cancelled") => {
                    guard.disarm();
                    return Err(ClientError::TaskCancelled {
                        task_id: task_id.clone(),
                    });
                }
                Some("input_required") => {
                    let handler = &match input {
                        Some(call) => call.over(&self.handler),
                        None => self.handler.clone(),
                    };
                    // Answer each outstanding request exactly once (the spec
                    // has clients dedup keys across consecutive polls; keys
                    // are unique over the task's lifetime), running multiple
                    // requests concurrently so one slow elicitation does not
                    // block sibling sampling/roots calls.
                    let mut responses = Map::new();
                    if let Some(requests) = current.get("inputRequests").and_then(Value::as_object)
                    {
                        let pending: Vec<(&String, &Value)> = requests
                            .iter()
                            .filter(|(key, _)| !answered.contains(*key))
                            .collect();
                        if !pending.is_empty() {
                            // Every new key runs a handler, and a task can
                            // name new ones for as long as it runs.
                            if answered.len().saturating_add(pending.len()) > MAX_TASK_INPUTS {
                                return Err(ClientError::Protocol(format!(
                                    "task {task_id} asked for more than \
                                     {MAX_TASK_INPUTS} inputs; giving up"
                                )));
                            }
                            if pending.len() > MAX_INPUT_REQUESTS {
                                return Err(ClientError::Protocol(format!(
                                    "task {task_id} asked for {} inputs at once; the client answers at most \
                                     {MAX_INPUT_REQUESTS} at once",
                                    pending.len()
                                )));
                            }
                            let input_timeout = self.conn.input_timeout();
                            let answers = futures::future::try_join_all(pending.into_iter().map(
                                |(key, req)| {
                                    let version = &self.version;
                                    async move {
                                        let req_method = req
                                            .get("method")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        let req_params = req.get("params").cloned();
                                        // Fires if this call is cancelled or dropped mid-handler.
                                        let cancel = turbomcp_core::CancellationToken::new();
                                        let _cancel_on_drop = cancel.clone().drop_guard();
                                        let ctx = HandlerContext::new(
                                            version.clone(),
                                            req_params.as_ref(),
                                            cancel,
                                        )
                                        .with_input_key(key.clone());
                                        tokio::time::timeout(
                                            input_timeout,
                                            dispatch_server_request(
                                                handler, &ctx, req_method, req_params,
                                            ),
                                        )
                                        .await
                                        .map_err(|_| ClientError::Timeout)?
                                        .map(|answer| (key.clone(), answer))
                                        .map_err(
                                            |source| ClientError::InputHandler {
                                                key: key.clone(),
                                                method: req_method.to_owned(),
                                                source: Box::new(source),
                                            },
                                        )
                                    }
                                },
                            ))
                            .await?;
                            for (key, answer) in answers {
                                answered.insert(key.clone());
                                responses.insert(key, answer);
                            }
                        }
                    }
                    if !responses.is_empty() {
                        // Answering a key twice is harmless (the server
                        // ignores answered keys), so a hiccup is retried.
                        self.retrying(ttl, first_seen, || {
                            self.task_update(&task_id, responses.clone())
                        })
                        .await?;
                    }
                }
                // `working` (or a status from a newer revision) → keep polling.
                _ => {}
            }
            refresh_ttl(&mut ttl, &current, "ttlMs");
            if ttl.is_some_and(|ttl| first_seen.elapsed() >= ttl) {
                return Err(ClientError::Timeout);
            }
            let interval = current
                .get("pollIntervalMs")
                .and_then(value_as_u64)
                .unwrap_or(DEFAULT_TASK_POLL_MS)
                .max(MIN_TASK_POLL_MS);
            tokio::time::sleep(until_next_poll(interval, ttl, first_seen)).await;
            current = self
                .retrying(ttl, first_seen, || self.task_get_raw(&task_id))
                .await?;
        }
    }

    /// Drive a `2025-11-25` core-Tasks handle to its terminal state (spec
    /// §Polling and §Result Retrieval): poll `tasks/get` at the
    /// server-suggested `pollInterval`, then fetch the outcome via
    /// `tasks/result`, which answers exactly what the underlying request
    /// would have, so a `failed` task surfaces its original JSON-RPC error
    /// through normal RPC propagation. A `cancelled` task is a protocol
    /// error; a finite `ttl` is the polling backstop.
    ///
    /// `input_required` calls `tasks/result` straight away ("the requestor
    /// SHOULD preemptively call `tasks/result`"): a server may deliver the
    /// pending elicitation on that request's stream, and the connection actor
    /// answers it there. Polling carries on alongside, so a `tasks/result`
    /// that outlives the request timeout just gets issued again.
    pub(super) async fn drive_legacy_task(
        &self,
        mut current: Value,
        cancel_on_drop: bool,
        input: Option<&ClientHandlers>,
    ) -> ClientResult<Value> {
        let task_id = current
            .get("taskId")
            .and_then(Value::as_str)
            .ok_or_else(|| ClientError::Decode("CreateTaskResult without a taskId".into()))?
            .to_owned();
        let mut guard = CancelTaskOnDrop::new(self, &task_id);
        if !cancel_on_drop {
            guard.disarm();
        }
        // Its input requests name it (`related-task`); they are this call's.
        let _input = input.map(|handlers| self.conn.route_task_input(&task_id, handlers.clone()));
        // TTL backstop, measured from when we first saw it (at or after
        // `createdAt`, so never stricter than the spec allows), against each
        // poll's TTL. Legacy types it `ttl` (ms); `null` ⇒ poll indefinitely.
        let first_seen = std::time::Instant::now();
        let mut ttl = None;
        let mut early: Option<futures::future::BoxFuture<'_, ClientResult<Value>>> = None;
        loop {
            match current.get("status").and_then(Value::as_str) {
                // Terminal either way: `tasks/result` answers the underlying
                // call's success value or its JSON-RPC error verbatim.
                Some("completed" | "failed") => {
                    guard.disarm();
                    return match early {
                        Some(pending) => match pending.await {
                            Err(e) if transient(&e) => self.task_result(&task_id, input).await,
                            outcome => outcome,
                        },
                        None => self.task_result(&task_id, input).await,
                    };
                }
                Some("cancelled") => {
                    guard.disarm();
                    return Err(ClientError::TaskCancelled {
                        task_id: task_id.clone(),
                    });
                }
                Some("input_required") if early.is_none() => {
                    early = Some(Box::pin(self.task_result(&task_id, input)));
                }
                // `working`, or a status from a newer revision → keep polling.
                _ => {}
            }
            refresh_ttl(&mut ttl, &current, "ttl");
            if ttl.is_some_and(|ttl| first_seen.elapsed() >= ttl) {
                return Err(ClientError::Timeout);
            }
            let interval = current
                .get("pollInterval")
                .and_then(value_as_u64)
                .unwrap_or(DEFAULT_TASK_POLL_MS)
                .max(MIN_TASK_POLL_MS);
            let nap = tokio::time::sleep(until_next_poll(interval, ttl, first_seen));
            if let Some(pending) = early.as_mut() {
                tokio::select! {
                    outcome = pending => match outcome {
                        // Our own request timeout, or the stream carrying it
                        // dropped, not the task failing: ask again on the
                        // next `input_required`.
                        Err(e) if transient(&e) => early = None,
                        outcome => {
                            guard.disarm();
                            return outcome;
                        }
                    },
                    () = nap => {}
                }
            } else {
                nap.await;
            }
            current = self
                .retrying(ttl, first_seen, || self.task_get_raw(&task_id))
                .await?;
        }
    }

    /// Run a task request (`tasks/get`, `tasks/update`), trying again after a
    /// failure that says nothing about the task: our own request timeout, a
    /// dropped response stream, an HTTP `5xx` or `429`. One slow poll used to
    /// end the drive, and cancel a task that was doing fine. Retries back off
    /// from half a second, stop at the task's TTL, and give up after
    /// [`MAX_TASK_RETRIES`] in a row.
    pub(super) async fn retrying<F, Fut>(
        &self,
        ttl: Option<Duration>,
        first_seen: std::time::Instant,
        mut op: F,
    ) -> ClientResult<Value>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = ClientResult<Value>>,
    {
        let mut failures = 0u32;
        loop {
            match op().await {
                Err(e)
                    if transient(&e)
                        && failures < MAX_TASK_RETRIES
                        && ttl.is_none_or(|ttl| first_seen.elapsed() < ttl) =>
                {
                    failures += 1;
                    let backoff = Duration::from_millis(250 << failures.min(7));
                    tracing::debug!(error = %e, failures, "task request failed; trying again");
                    let backoff = match ttl {
                        Some(ttl) => backoff.min(ttl.saturating_sub(first_seen.elapsed())),
                        None => backoff,
                    };
                    tokio::time::sleep(backoff).await;
                }
                other => return other,
            }
        }
    }

    /// `tasks/result` (`2025-11-25`): blocks until the task is terminal, then
    /// answers what the underlying request would have. The task's input
    /// requests arrive on its stream, so the call's own handlers (`input`)
    /// answer them.
    pub(super) async fn task_result(
        &self,
        task_id: &str,
        input: Option<&ClientHandlers>,
    ) -> ClientResult<Value> {
        let mut params = Map::new();
        params.insert("taskId".into(), json!(task_id));
        let wait = Wait {
            input: input.cloned(),
            ..Wait::default()
        };
        self.versioned_request_waiting(request::TASKS_RESULT, params, Extensions::new(), wait)
            .await
    }

    /// Issue an MRTR-capable request (`tools/call`, `resources/read`,
    /// `prompts/get`), driving the draft input-required loop.
    ///
    /// On the modern path a server can answer `{ resultType: "input_required",
    /// inputRequests, requestState }`; this gathers each packaged request via the
    /// registered handlers and re-issue the call with `inputResponses` + the echoed
    /// `requestState`, until a real result comes back. On the legacy path the
    /// server elicits inline (handled by the connection actor), so the first
    /// result is final and the loop runs exactly once.
    ///
    /// `facts` go to the transport on every round, and `per` (one call's
    /// options) applies to each.
    pub(super) async fn mrtr_request_with(
        &self,
        method: &str,
        original: Map<String, Value>,
        facts: Extensions,
        per: &Prepared,
    ) -> ClientResult<Value> {
        self.mrtr_rounds(method, original, facts, per)
            .await
            .map(|(result, _)| result)
    }

    /// [`mrtr_request_with`](Self::mrtr_request_with), and whether the final
    /// result answered a retry (one carrying `inputResponses` or
    /// `requestState`), which caching.mdx says MUST NOT be cached.
    pub(super) async fn mrtr_rounds(
        &self,
        method: &str,
        original: Map<String, Value>,
        facts: Extensions,
        per: &Prepared,
    ) -> ClientResult<(Value, bool)> {
        self.mrtr_rounds_with_recovery(method, original, facts, per)
            .await
            .map_err(|err| err.0)
    }

    /// [`mrtr_rounds`](Self::mrtr_rounds), returning the kept `original`
    /// params map alongside an error on `2026-07-28` so callers such as
    /// `tools/call` can recover `arguments` for a single `HEADER_MISMATCH`
    /// retry without cloning them up front.
    pub(super) async fn mrtr_rounds_with_recovery(
        &self,
        method: &str,
        mut original: Map<String, Value>,
        facts: Extensions,
        per: &Prepared,
    ) -> Result<(Value, bool), Box<(ClientError, Option<Map<String, Value>>)>> {
        per.stamp(&mut original);
        // Only `2026-07-28` asks for input by answering `input_required`,
        // so only there can a round need the original again.
        if self.version.is_stateful() {
            let result = self
                .versioned_request_waiting(method, original, facts, per.wait())
                .await
                .map_err(|e| Box::new((e, None)))?;
            return self
                .settle_claimed(method, result)
                .await
                .map(|v| (v, false))
                .map_err(|e| Box::new((e, None)));
        }
        let mut params = original.clone();
        let mut state_only_rounds = 0u32;
        let reissuable = REISSUABLE.contains(&method);
        for round in 0..MAX_MRTR_ROUNDS {
            let result = match self
                .versioned_request_once(method, params, facts.clone(), per.wait())
                .await
            {
                Ok(result) => result,
                Err(ClientError::StreamLost) if reissuable && round == 0 => {
                    tracing::debug!(method, "response stream lost; re-issuing once");
                    match self
                        .versioned_request_once(method, original.clone(), facts.clone(), per.wait())
                        .await
                    {
                        Ok(result) => result,
                        Err(e) => return Err(Box::new((e, Some(original)))),
                    }
                }
                Err(e) => return Err(Box::new((e, (round == 0).then_some(original)))),
            };
            if !self
                .result_is_input_required(&result)
                .map_err(|e| Box::new((e, None)))?
            {
                return self
                    .settle_claimed(method, result)
                    .await
                    .map(|v| (v, round > 0))
                    .map_err(|e| Box::new((e, None)));
            }

            // Validate `InputRequiredResult` shape before spending a round:
            // `requestState` (if present) must be a string, `inputRequests`
            // (if present and non-null) must be an object, and at least one
            // of non-empty `inputRequests` or `requestState` MUST be present.
            let request_state = match result.get("requestState") {
                None => None,
                Some(Value::String(s)) => Some(Value::String(s.clone())),
                Some(_) => {
                    return Err(Box::new((
                        ClientError::Protocol(
                            "InputRequiredResult `requestState` must be a string".into(),
                        ),
                        None,
                    )));
                }
            };
            let requests = match result.get("inputRequests") {
                None | Some(Value::Null) => None,
                Some(Value::Object(map)) if !map.is_empty() => Some(map),
                Some(Value::Object(_)) => None,
                Some(_) => {
                    return Err(Box::new((
                        ClientError::Protocol(
                            "InputRequiredResult `inputRequests` must be an object".into(),
                        ),
                        None,
                    )));
                }
            };
            if requests.is_none() && request_state.is_none() {
                return Err(Box::new((
                    ClientError::Protocol(
                        "InputRequiredResult must contain `inputRequests` or `requestState`".into(),
                    ),
                    None,
                )));
            }

            // Check round exhaustion BEFORE invoking user/LLM input handlers
            // or sleeping so the final round never wastes work whose answers
            // would be immediately discarded.
            if round + 1 == MAX_MRTR_ROUNDS {
                return Err(Box::new((
                    ClientError::MrtrExhausted {
                        rounds: MAX_MRTR_ROUNDS,
                    },
                    None,
                )));
            }

            // Each retry is the original request plus what *this* round
            // asked for, and nothing from an earlier one: "If the
            // `InputRequiredResult` does not contain a `requestState` field,
            // the client MUST NOT include one in the retry." Keeping the last
            // round's state echoed a token the server had stopped issuing,
            // which it must reject.
            params = original.clone();
            if let Some(requests) = requests {
                // The call's own handlers answer what it asks, over the
                // client's.
                let handlers = match &per.input {
                    Some(call) => call.over(&self.handler),
                    None => self.handler.clone(),
                };
                if requests.len() > MAX_INPUT_REQUESTS {
                    return Err(Box::new((
                        ClientError::Protocol(format!(
                            "server asked for {} inputs in one round; the client answers at most \
                             {MAX_INPUT_REQUESTS} at once",
                            requests.len()
                        )),
                        None,
                    )));
                }
                // Answered concurrently: they are independent by construction,
                // and one slow human should not serialize the rest.
                let input_timeout = self.conn.input_timeout();
                let answers = futures::future::try_join_all(requests.iter().map(|(key, req)| {
                    let handler = &handlers;
                    let version = &self.version;
                    async move {
                        let req_method = req
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let req_params = req.get("params").cloned();
                        // Fires if the call is cancelled or dropped mid-round.
                        let cancel = turbomcp_core::CancellationToken::new();
                        let _cancel_on_drop = cancel.clone().drop_guard();
                        let ctx = HandlerContext::new(version.clone(), req_params.as_ref(), cancel)
                            .with_input_key(key.clone());
                        tokio::time::timeout(
                            input_timeout,
                            dispatch_server_request(handler, &ctx, req_method, req_params),
                        )
                        .await
                        .map_err(|_| ClientError::Timeout)?
                        .map(|answer| (key.clone(), answer))
                        .map_err(|source| ClientError::InputHandler {
                            key: key.clone(),
                            method: req_method.to_owned(),
                            source: Box::new(source),
                        })
                    }
                }))
                .await
                .map_err(|e| Box::new((e, None)))?;
                params.insert(
                    "inputResponses".into(),
                    Value::Object(answers.into_iter().collect()),
                );
            } else {
                // No questions, only a token to bring back: the server is
                // shedding load or pacing a long operation. "The client MAY
                // retry the original request immediately", but a back-to-back
                // loop is exactly the load it is shedding.
                state_only_rounds += 1;
                let backoff = Duration::from_millis(50 << state_only_rounds.min(6));
                tokio::time::sleep(backoff).await;
            }
            if let Some(state) = request_state {
                params.insert("requestState".into(), state);
            }
        }
        Err(Box::new((
            ClientError::MrtrExhausted {
                rounds: MAX_MRTR_ROUNDS,
            },
            None,
        )))
    }

    /// Hand a result whose `resultType` a client extension claims to that
    /// extension to settle; any other result is final as it is.
    pub(super) async fn settle_claimed(&self, method: &str, result: Value) -> ClientResult<Value> {
        let claimed = result
            .get("resultType")
            .and_then(Value::as_str)
            .and_then(|kind| self.handler.claiming_result(kind))
            .cloned();
        match claimed {
            Some(extension) => extension.settle(self, method, result).await,
            None => Ok(result),
        }
    }

    /// Classify a 2026-07-28 result by its `resultType`.
    ///
    /// "A `resultType` of any value unrecognized by the client MUST be
    /// considered invalid", and an absent one MUST be treated as `"complete"`.
    /// A value that isn't a string is unrecognized too, never absent.
    /// `"task"` is recognized only by a client that declared the Tasks
    /// extension, the only one a server may send it to. The stateful
    /// revisions have no `resultType`, so nothing is checked there.
    pub(super) fn result_is_input_required(&self, result: &Value) -> ClientResult<bool> {
        if self.version.is_stateful() {
            return Ok(false);
        }
        let kind = match result.get("resultType") {
            None => return Ok(false),
            Some(Value::String(kind)) => kind.as_str(),
            Some(_) => {
                return Err(ClientError::Protocol(
                    "server answered with a resultType that isn't a string".into(),
                ));
            }
        };
        match kind {
            neutral::result_type::COMPLETE => Ok(false),
            neutral::result_type::INPUT_REQUIRED => Ok(true),
            RESULT_TYPE_TASK if self.declares_extension(TASKS_EXTENSION) => Ok(false),
            other if self.handler.claiming_result(other).is_some() => Ok(false),
            other => Err(ClientError::Protocol(format!(
                "server answered with an unrecognized resultType `{other}`"
            ))),
        }
    }

    /// Whether this client declared the extension `id`.
    pub(super) fn declares_extension(&self, id: &str) -> bool {
        self.request_meta
            .get(keys::CLIENT_CAPABILITIES)
            .and_then(|caps| caps.get("extensions"))
            .and_then(Value::as_object)
            .is_some_and(|extensions| extensions.contains_key(id))
    }

    /// Issue a request stamped with the negotiated version: the modern
    /// `_meta` envelope on `2026-07-28`, and on every revision a
    /// [`WireVersion`] fact for transports that state it outside the message
    /// (Streamable HTTP's `MCP-Protocol-Version`, required on all
    /// post-negotiation requests by both revisions' transports specs).
    pub(super) async fn versioned_request(
        &self,
        method: &str,
        params: Map<String, Value>,
    ) -> ClientResult<Value> {
        self.versioned_request_with(method, params, Extensions::new())
            .await
    }

    /// [`versioned_request`](Self::versioned_request), plus facts of the
    /// caller's for the transport (the `Mcp-Param-*` mirrors of a
    /// `tools/call`).
    pub(super) async fn versioned_request_with(
        &self,
        method: &str,
        params: Map<String, Value>,
        facts: Extensions,
    ) -> ClientResult<Value> {
        self.versioned_request_waiting(method, params, facts, Wait::default())
            .await
    }

    /// [`versioned_request_with`](Self::versioned_request_with), waiting as
    /// `wait` says.
    pub(super) async fn versioned_request_waiting(
        &self,
        method: &str,
        mut params: Map<String, Value>,
        mut facts: Extensions,
        wait: Wait,
    ) -> ClientResult<Value> {
        self.stamp_version(&mut params, &mut facts);
        let params = Value::Object(params);
        // A copy for the re-issue, kept only for the methods that get one:
        // a `tools/call`'s arguments can be megabytes.
        let again = REISSUABLE
            .contains(&method)
            .then(|| (params.clone(), facts.clone(), wait.clone()));
        let result = match self
            .conn
            .request_waiting(method, Some(params), facts, wait)
            .await
        {
            // The stream carrying the response broke first. `Connection` mints
            // a fresh id per request, which is what "re-issue it as a new
            // request with a new request ID" asks for; once is enough to ride
            // out a proxy or load balancer dropping one stream.
            Err(ClientError::StreamLost) if let Some((params, facts, wait)) = again => {
                tracing::debug!(method, "response stream lost; re-issuing once");
                self.conn
                    .request_waiting(method, Some(params), facts, wait)
                    .await
            }
            other => other,
        }?;
        // Every result, not only the three that can ask for input: an
        // unrecognized `resultType` "MUST be considered invalid" wherever it
        // turns up, and an invalid list result was otherwise decoded (and
        // cached) as if it were complete.
        if self.result_is_input_required(&result)? && !MRTR_METHODS.contains(&method) {
            return Err(ClientError::Protocol(format!(
                "server answered `{method}` with `input_required`, which only \
                 tools/call, resources/read and prompts/get may return"
            )));
        }
        Ok(result)
    }

    /// [`versioned_request_waiting`](Self::versioned_request_waiting) without
    /// cloning `params` for `StreamLost` re-issue (used when the caller
    /// already retains `original`, avoiding a redundant deep clone).
    pub(super) async fn versioned_request_once(
        &self,
        method: &str,
        mut params: Map<String, Value>,
        mut facts: Extensions,
        wait: Wait,
    ) -> ClientResult<Value> {
        self.stamp_version(&mut params, &mut facts);
        let result = self
            .conn
            .request_waiting(method, Some(Value::Object(params)), facts, wait)
            .await?;
        if self.result_is_input_required(&result)? && !MRTR_METHODS.contains(&method) {
            return Err(ClientError::Protocol(format!(
                "server answered `{method}` with `input_required`, which only \
                 tools/call, resources/read and prompts/get may return"
            )));
        }
        Ok(result)
    }

    /// Stamp a request with the negotiated version: the `2026-07-28` `_meta`
    /// envelope, merged into any `_meta` the caller set (a progress token)
    /// rather than clobbering it, and on every revision a [`WireVersion`]
    /// fact for the transport.
    pub(super) fn stamp_version(&self, params: &mut Map<String, Value>, facts: &mut Extensions) {
        if self.version == ProtocolVersion::V2026_07_28 {
            match params.get_mut("_meta") {
                None => {
                    params.insert("_meta".into(), self.request_meta_value.clone());
                }
                Some(Value::Object(meta)) => {
                    for (key, value) in &self.request_meta {
                        if !meta.contains_key(key) {
                            meta.insert(key.clone(), value.clone());
                        }
                    }
                }
                Some(_) => {}
            }
        }
        if facts.is_empty() {
            *facts = self.wire_facts.clone();
        } else {
            facts.extend(&self.wire_facts);
        }
    }

    /// Resolve one call's options against this session.
    pub(super) fn prepare(&self, options: &CallOptions) -> ClientResult<Prepared> {
        const CACHE_SAFE_META: &[&str] =
            &[keys::PROGRESS_TOKEN, "traceparent", "tracestate", "baggage"];
        let mut meta = options.checked_meta()?;
        let custom_meta = options
            .meta
            .keys()
            .any(|k| !CACHE_SAFE_META.contains(&k.as_str()));
        if let Some(level) = options.log_level {
            if !self.version.is_stateless() {
                return Err(ClientError::Unsupported {
                    method: "notifications/message".to_owned(),
                    revision: self.version.clone(),
                    instead: format!(
                        "a per-call log level needs 2026-07-28; this {} session sets its level with `set_level`",
                        self.version.as_str()
                    ),
                });
            }
            meta.insert(keys::LOG_LEVEL.into(), json!(level));
        }
        let progress = options.wants_progress().then(|| {
            self.conn
                .progress_routes()
                .register(options.on_progress.clone())
        });
        if let Some(registration) = &progress {
            meta.insert(keys::PROGRESS_TOKEN.into(), json!(registration.token));
        }
        Ok(Prepared {
            meta,
            custom_meta,
            timeout: options.timeout,
            reset_on_progress: options.reset_timeout_on_progress,
            progress,
            input: options.input.clone(),
        })
    }

    /// Run one call under its options' overall limit and cancellation. Either
    /// drops the call, which tells the server to stop.
    pub(super) async fn run<T>(
        &self,
        options: &CallOptions,
        call: impl std::future::Future<Output = ClientResult<T>>,
    ) -> ClientResult<T> {
        let bounded = async {
            match options.max_total_timeout {
                Some(max) => tokio::time::timeout(max, call)
                    .await
                    .unwrap_or(Err(ClientError::Timeout)),
                None => call.await,
            }
        };
        match &options.cancel {
            Some(token) => {
                if token.is_cancelled() {
                    return Err(ClientError::Cancelled);
                }
                tokio::select! {
                    biased;
                    () = token.cancelled() => Err(ClientError::Cancelled),
                    result = bounded => result,
                }
            }
            None => bounded.await,
        }
    }

    /// Decode a result into a [`neutral`] type via the negotiated version's wire
    /// shape: deserialize as `D` (draft) or `L` (legacy), then convert.
    /// [`decode`](Self::decode) for a list result, leaving out the items
    /// under `key` that don't decode when [`ClientBuilder::with_lenient_lists`]
    /// is on.
    pub(super) fn decode_list<D, L, DI, LI, N>(
        &self,
        value: Value,
        method: &str,
        key: &str,
    ) -> ClientResult<N>
    where
        D: DeserializeOwned + Into<N>,
        L: DeserializeOwned + Into<N>,
        DI: DeserializeOwned,
        LI: DeserializeOwned,
    {
        if !self.lenient_lists {
            return self.decode::<D, L, N>(value);
        }
        self.decode_leaving_out::<D, L, DI, LI, N>(value, method, key)
    }

    /// [`decode`](Self::decode), leaving out the items of the array under
    /// `key` that don't decode as `DI` (draft) or `LI` (legacy), each logged
    /// at `warn`. Fails as `decode` does when no item was at fault.
    pub(super) fn decode_leaving_out<D, L, DI, LI, N>(
        &self,
        value: Value,
        method: &str,
        key: &str,
    ) -> ClientResult<N>
    where
        D: DeserializeOwned + Into<N>,
        L: DeserializeOwned + Into<N>,
        DI: DeserializeOwned,
        LI: DeserializeOwned,
    {
        // Zero-clone fast path: deserialize by reference so we only touch
        // `value` when strict decoding actually fails.
        let strict: ClientResult<N> = if self.version == ProtocolVersion::V2026_07_28 {
            D::deserialize(&value)
                .map(Into::into)
                .map_err(|e| ClientError::Decode(e.to_string()))
        } else {
            L::deserialize(&value)
                .map(Into::into)
                .map_err(|e| ClientError::Decode(e.to_string()))
        };
        let mut value = value;
        if strict.is_ok() {
            return strict;
        }
        let Some(Value::Array(items)) = value.get_mut(key) else {
            // Re-run through `serde_path_to_error` on the cold error path so
            // the caller still gets the exact failing field path.
            return self.decode::<D, L, N>(value);
        };
        let stateless = self.version == ProtocolVersion::V2026_07_28;
        let before = items.len();
        let mut index = 0usize;
        items.retain(|item| {
            let decoded = if stateless {
                DI::deserialize(item).map(drop)
            } else {
                LI::deserialize(item).map(drop)
            };
            let keep = match decoded {
                Ok(()) => true,
                Err(why) => {
                    tracing::warn!(
                        method,
                        key,
                        index,
                        name = item.get("name").and_then(serde_json::Value::as_str),
                        error = %why,
                        "left out an item this client can't decode"
                    );
                    false
                }
            };
            index += 1;
            keep
        });
        if items.len() == before {
            // No item was at fault; re-run through `serde_path_to_error` so
            // top-level/sibling field errors keep their full JSON path.
            return self.decode::<D, L, N>(value);
        }
        self.decode::<D, L, N>(value)
    }

    pub(super) fn decode<D, L, N>(&self, value: Value) -> ClientResult<N>
    where
        D: DeserializeOwned + Into<N>,
        L: DeserializeOwned + Into<N>,
    {
        if self.version == ProtocolVersion::V2026_07_28 {
            crate::error::decode::<D>(value).map(Into::into)
        } else {
            crate::error::decode::<L>(value).map(Into::into)
        }
    }
}

/// How many task requests in a row [`Client::retrying`] tries again.
const MAX_TASK_RETRIES: u32 = 8;

/// Whether a failed request says nothing about what it asked for: it may
/// well succeed if sent again.
fn transient(error: &ClientError) -> bool {
    match error {
        ClientError::Timeout | ClientError::StreamLost => true,
        ClientError::Http(failure) => failure.status >= 500 || failure.status == 429,
        _ => false,
    }
}

/// The id of the task a `tools/call` answer says the call became, on either
/// revision: a `resultType: "task"` result (`2026-07-28`), or a
/// `CreateTaskResult`'s `task` (`2025-11-25`; `content` is required on a real
/// `CallToolResult`, so its absence next to a `task` is unambiguous).
pub(super) fn created_task(answer: &Value) -> Option<String> {
    let task = if answer.get("resultType").and_then(Value::as_str) == Some(RESULT_TYPE_TASK) {
        answer
    } else if answer.get("content").is_none() {
        answer.get("task")?
    } else {
        return None;
    };
    task.get("taskId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Convert a JSON number (including exact integral float forms such as
/// `-32602.0` or `-3.2602e4` within ±2^53) to `i64`. Rejects fractional
/// numbers, NaN, infinity, and out-of-range values.
pub(crate) fn value_as_i64(value: &Value) -> Option<i64> {
    const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    let number = value.as_number()?;
    if let Some(n) = number.as_i64() {
        return Some(n);
    }
    let f = number.as_f64()?;
    if !(-EXACT..=EXACT).contains(&f) {
        return None;
    }
    let n = f as i64;
    #[allow(clippy::cast_precision_loss)] // within ±2^53, exact
    (n as f64 == f).then_some(n)
}

/// Convert a JSON number (including exact non-negative integral float forms
/// such as `2000.0` or `6e4` within 0..=2^53) to `u64`.
pub(crate) fn value_as_u64(value: &Value) -> Option<u64> {
    const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
    let number = value.as_number()?;
    if let Some(n) = number.as_u64() {
        return Some(n);
    }
    let f = number.as_f64()?;
    if !(0.0..=EXACT).contains(&f) {
        return None;
    }
    let n = f as u64;
    #[allow(clippy::cast_precision_loss)] // within 0..=2^53, exact
    (n as f64 == f).then_some(n)
}

/// Take a task's TTL from its latest description: a number replaces it,
/// `null` makes it unlimited, and a description that leaves it out (which the
/// spec doesn't allow) keeps the last one seen.
pub(super) fn refresh_ttl(ttl: &mut Option<Duration>, task: &Value, key: &str) {
    match task.get(key) {
        Some(Value::Null) => *ttl = None,
        Some(value) => {
            if let Some(ms) = value_as_u64(value) {
                *ttl = Some(Duration::from_millis(ms));
            }
        }
        None => {}
    }
}

/// Build `*/list` params from an optional pagination cursor.
pub(super) fn list_params(cursor: Option<&str>) -> Map<String, Value> {
    let mut params = Map::new();
    if let Some(cursor) = cursor {
        params.insert("cursor".into(), json!(cursor));
    }
    params
}

/// Sends `tasks/cancel` for a task its driver stopped waiting on.
///
/// "For task-augmented requests, the `tasks/cancel` request MUST be used
/// instead of the `notifications/cancelled` notification", so the ordinary
/// abandon path (which rightly withholds the notification for these) leaves
/// the server running the task to its TTL. Dropping the call's future, a
/// failed input handler, and the TTL backstop all end up here; a task that
/// reached a terminal state disarms it.
pub(super) struct CancelTaskOnDrop<'a> {
    pub(super) client: &'a Client,
    pub(super) task_id: Option<String>,
}

impl<'a> CancelTaskOnDrop<'a> {
    pub(super) fn new(client: &'a Client, task_id: &str) -> Self {
        Self {
            client,
            task_id: Some(task_id.to_owned()),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.task_id = None;
    }
}

impl Drop for CancelTaskOnDrop<'_> {
    fn drop(&mut self) {
        let Some(task_id) = self.task_id.take() else {
            return;
        };
        // `Drop` can't await, so the cancel goes out on its own task: at most
        // `MAX_ABANDONED_CANCELS` at once, each bounded by the request
        // timeout, and nothing to do outside a runtime (the connection is
        // going with it). Past the bound the task is left to its TTL rather
        // than spawning without limit in a storm of abandoned calls.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(permit) = Arc::clone(&self.client.abandoned).try_acquire_owned() else {
            tracing::debug!(%task_id, "too many abandoned tasks being cancelled; left to its TTL");
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _permit = permit;
            if let Err(error) = client.task_cancel(&task_id).await {
                tracing::debug!(%task_id, %error, "tasks/cancel for an abandoned task failed");
            }
        });
    }
}

#[cfg(test)]
mod number_tests {
    use super::{value_as_i64, value_as_u64};
    use serde_json::json;

    #[test]
    fn exact_integral_float_forms_convert_and_fractionals_reject() {
        assert_eq!(value_as_i64(&json!(-32602)), Some(-32602));
        assert_eq!(value_as_i64(&json!(-32602.0)), Some(-32602));
        assert_eq!(value_as_i64(&json!(-3.2602e4)), Some(-32602));
        assert_eq!(value_as_i64(&json!(0.0)), Some(0));
        assert_eq!(value_as_i64(&json!(-0.0)), Some(0));
        assert_eq!(
            value_as_i64(&json!(9_007_199_254_740_992.0)),
            Some(1i64 << 53)
        );
        assert_eq!(value_as_i64(&json!(1.5)), None);
        assert_eq!(value_as_i64(&json!(-1.5)), None);
        assert_eq!(value_as_i64(&json!(1e30)), None);
        assert_eq!(value_as_i64(&json!("100")), None);

        assert_eq!(value_as_u64(&json!(60000)), Some(60000));
        assert_eq!(value_as_u64(&json!(60000.0)), Some(60000));
        assert_eq!(value_as_u64(&json!(2e3)), Some(2000));
        assert_eq!(value_as_u64(&json!(-0.0)), Some(0));
        assert_eq!(value_as_u64(&json!(u64::MAX)), Some(u64::MAX));
        assert_eq!(value_as_u64(&json!(-1.0)), None);
        assert_eq!(value_as_u64(&json!(-1)), None);
        assert_eq!(value_as_u64(&json!(1.25)), None);
        assert_eq!(value_as_u64(&json!(1e30)), None);
        assert_eq!(value_as_u64(&json!("60000")), None);
    }
}
