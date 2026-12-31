use super::*;

/// Re-establish an expired session — once, however many requests noticed it.
///
/// Returns whether the caller should retry: `true` when a live session is now
/// in place (this call established it, or a concurrent one already had) and
/// `false` when there is no handshake to replay.
/// The state a `2025-11-25` session holds besides its handshake: the log
/// level the client chose and the resources it subscribed to. A replacement
/// session starts without them, so recovery sets them up again; without it,
/// `resources/updated` and log messages silently stopped after the server
/// expired a session.
#[derive(Default)]
pub(super) struct SessionReplay {
    pub(super) log_level: Option<serde_json::Value>,
    pub(super) subscriptions: std::collections::BTreeMap<String, Option<serde_json::Value>>,
}

/// Maximum resource subscriptions recorded for session-recovery replay.
pub(super) const MAX_REPLAY_SUBSCRIPTIONS: usize = 1024;

/// Case-insensitive `Content-Type: text/event-stream` check (ignoring parameters
/// such as `; charset=utf-8`).
pub(super) fn is_event_stream(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
}

impl SessionReplay {
    pub(super) fn record(&mut self, method: &str, params: Option<&serde_json::Value>) {
        let uri = || {
            params
                .and_then(|p| p.get("uri"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        match method {
            request::LOGGING_SET_LEVEL => self.log_level = params.cloned(),
            request::RESOURCES_SUBSCRIBE => {
                if let Some(uri) = uri()
                    && (self.subscriptions.contains_key(&uri)
                        || self.subscriptions.len() < MAX_REPLAY_SUBSCRIPTIONS)
                {
                    self.subscriptions.insert(uri, params.cloned());
                }
            }
            request::RESOURCES_UNSUBSCRIBE => {
                if let Some(uri) = uri() {
                    self.subscriptions.remove(&uri);
                }
            }
            _ => {}
        }
    }

    /// The requests that set this state up on a new session.
    pub(super) fn requests(&self) -> Vec<JsonRpcMessage> {
        let level = self
            .log_level
            .iter()
            .map(|params| (request::LOGGING_SET_LEVEL, Some(params.clone())));
        let subscriptions = self
            .subscriptions
            .values()
            .map(|params| (request::RESOURCES_SUBSCRIBE, params.clone()));
        level
            .chain(subscriptions)
            .enumerate()
            .map(|(n, (method, params))| {
                // Ids of the transport's own, apart from the client's integers.
                JsonRpcMessage::Request(turbomcp_core::JsonRpcRequest::new(
                    format!("turbomcp-session-replay-{n}"),
                    method,
                    params,
                ))
            })
            .collect()
    }
}

pub(super) async fn recover_session(
    shared: &Arc<Shared>,
    sent: Option<&str>,
) -> Result<bool, String> {
    let _single_flight = shared.recovery.lock().await;
    // Whoever held the lock first may have replaced the session already, in
    // which case this request only needs re-sending against the new one.
    let current = shared.session.lock().clone();
    if let Some(current) = &current
        && Some(current.as_str()) != sent
    {
        return Ok(true);
    }
    let Some(handshake) = shared.handshake.lock().clone() else {
        return Ok(false);
    };
    // The dead session's questions die with it, before the next session can
    // ask one under the same id.
    shared.forget_session(sent).await;
    // The dead id stays until the new one replaces it in one step. Clearing
    // it first sent every request started during the re-handshake without a
    // session, and the server's `400` for that is final; with the old id they
    // get a `404` and queue behind this recovery instead.
    reinitialize(shared, &handshake).await?;
    Ok(true)
}

/// Re-establish an expired session by replaying the handshake, with no session
/// id attached.
///
/// Deliberately bypasses `pump`: this POST must not itself attempt session
/// recovery, and its response frames are the handshake's, which the typed
/// client above already saw the first time and must not see again. Only the
/// new `Mcp-Session-Id` is kept.
pub(super) async fn reinitialize(
    shared: &Arc<Shared>,
    handshake: &JsonRpcMessage,
) -> Result<(), String> {
    let body = serde_json::to_string(handshake).map_err(|e| format!("encode failed: {e}"))?;
    let mut attempts = 0u8;
    let resp = loop {
        let auth = match &shared.bearer {
            Some(source) => source.authorize_request("POST", &shared.url).await,
            None => None,
        };
        let mut req = shared
            .http
            .post(&shared.url)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .timeout(shared.limits.body_timeout)
            .body(body.clone());
        if let Some(auth) = &auth {
            req = apply_request_auth(req, auth)?;
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("re-initialize failed: {}", e.without_url()))?;
        let status = resp.status();
        let resp_nonce = dpop_nonce(resp.headers());
        if status.is_success() {
            if let (Some(source), Some(nonce)) = (&shared.bearer, resp_nonce.as_deref()) {
                source.on_dpop_nonce(&shared.url, nonce).await;
            }
            break resp;
        }
        if matches!(status.as_u16(), 401 | 403)
            && attempts < 3
            && let Some(source) = &shared.bearer
        {
            let challenge = www_authenticate(resp.headers());
            if matches!(
                source
                    .on_http_challenge(
                        status.as_u16(),
                        challenge.as_deref(),
                        resp_nonce.as_deref(),
                        &shared.url,
                        auth.as_ref().map(|a| a.token.as_str()),
                    )
                    .await,
                Ok(true)
            ) {
                attempts += 1;
                continue;
            }
        }
        return Err(format!("re-initialize answered {status}"));
    };
    let Some(sid) = resp
        .headers()
        .get(headers::SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    else {
        return Err("re-initialize established no session".into());
    };
    let is_sse = is_event_stream(resp.headers());
    // The frames are a repeat of a handshake the client has already
    // processed, except for one thing: a server that negotiates a different
    // revision this time has changed the wire under the client, which was
    // told the first answer. Refuse it rather than speak the wrong shape.
    let body = bounded_body(resp, &shared.limits)
        .await
        .map_err(|e| format!("re-initialize body failed: {e}"))?;
    let frame = extract_handshake_frame(&body, is_sse)
        .ok_or_else(|| "re-initialize returned no JSON-RPC frame".to_owned())?;
    if frame.get("error").is_some() {
        return Err("re-initialize returned a JSON-RPC error".into());
    }
    let result = frame
        .get("result")
        .ok_or_else(|| "re-initialize returned no result".to_owned())?;
    let negotiated = result
        .get("protocolVersion")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if negotiated
        .as_deref()
        .is_some_and(|v| !ProtocolVersion::from_wire(v).is_stateful())
    {
        return Err("re-initialize negotiated a stateless protocol version".into());
    }
    let expected = shared.version.get();
    if let (Some(negotiated), Some(expected)) = (&negotiated, &expected)
        && negotiated.as_str() != expected.as_ref()
    {
        return Err(format!(
            "the replacement session negotiated {negotiated}, not {expected}"
        ));
    }
    // "After successful initialization, the client MUST send an `initialized`
    // notification." A new session is a new initialization, and a server may
    // refuse everything until it arrives. Commit `shared.session` *after* this
    // succeeds so concurrent waiters never see a half-initialized session id.
    let initialized = serde_json::to_string(&JsonRpcMessage::Notification(
        turbomcp_core::JsonRpcNotification::new(notification::INITIALIZED, None),
    ))
    .map_err(|e| format!("encode failed: {e}"))?;
    let mut init_attempts = 0u8;
    loop {
        let mut req = shared
            .http
            .post(&shared.url)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .header(headers::SESSION_ID, sid.as_str())
            .timeout(shared.limits.body_timeout)
            .body(initialized.clone());
        if let Some(version) = shared.version.get() {
            req = req.header(headers::PROTOCOL_VERSION, version.as_ref());
        }
        let auth = match &shared.bearer {
            Some(source) => source.authorize_request("POST", &shared.url).await,
            None => None,
        };
        if let Some(auth) = &auth {
            req = apply_request_auth(req, auth)?;
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("initialized notification failed: {}", e.without_url()))?;
        let status = resp.status();
        let resp_nonce = dpop_nonce(resp.headers());
        if status.is_success() {
            if let (Some(source), Some(nonce)) = (&shared.bearer, resp_nonce.as_deref()) {
                source.on_dpop_nonce(&shared.url, nonce).await;
            }
            break;
        }
        if matches!(status.as_u16(), 401 | 403)
            && init_attempts < 1
            && let Some(source) = &shared.bearer
        {
            let challenge = www_authenticate(resp.headers());
            if matches!(
                source
                    .on_http_challenge(
                        status.as_u16(),
                        challenge.as_deref(),
                        resp_nonce.as_deref(),
                        &shared.url,
                        auth.as_ref().map(|a| a.token.as_str()),
                    )
                    .await,
                Ok(true)
            ) {
                init_attempts += 1;
                continue;
            }
        }
        return Err(format!("initialized notification answered {status}"));
    }
    *shared.session.lock() = Some(sid.clone());
    shared
        .session_changed
        .send_modify(|seq| *seq = seq.wrapping_add(1));
    // The session's own state, set up again, before the call that found the
    // session expired goes on. On a task of its own: that call can be given
    // up on (its timeout, a notification's cap) partway through a long
    // replay, and the new session is in place by then, so a replay cut short
    // would never be finished. Dropping the handle leaves the task running.
    let replay = shared.replay.lock().requests();
    if !replay.is_empty() {
        let replaying = Arc::clone(shared);
        let restoring = shared.tasks.spawn(async move {
            tokio::select! {
                () = replaying.shutdown.cancelled() => {}
                () = restore(&replaying, &sid, replay) => {}
            }
        });
        let _ = restoring.await;
    }
    Ok(())
}

/// Send `replay` (the subscriptions and log level a session had) on the new
/// session `sid`. Best effort: a refusal (a resource that no longer exists)
/// is the server's answer to give, and the session itself is fine.
async fn restore(shared: &Shared, sid: &str, replay: Vec<JsonRpcMessage>) {
    for request in replay {
        let Ok(body) = serde_json::to_string(&request) else {
            continue;
        };
        let mut req = shared
            .http
            .post(&shared.url)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .header(headers::SESSION_ID, sid)
            .body(body);
        if let Some(version) = shared.version.get() {
            req = req.header(headers::PROTOCOL_VERSION, version.as_ref());
        }
        let Ok(req) = shared.authorize("POST", req).await else {
            continue;
        };
        match tokio::time::timeout(shared.limits.header_timeout, req.send()).await {
            Ok(Ok(resp)) => {
                if resp.status().is_success()
                    && let (Some(source), Some(nonce)) =
                        (&shared.bearer, dpop_nonce(resp.headers()).as_deref())
                {
                    source.on_dpop_nonce(&shared.url, nonce).await;
                }
                let _ = bounded_body(resp, &shared.limits).await;
            }
            Ok(Err(e)) => {
                tracing::debug!(error = %e.without_url(), "could not restore session state");
            }
            Err(_) => {
                tracing::debug!("timed out restoring session state");
            }
        }
    }
}

/// Extract the first JSON-RPC frame from an `initialize` response body
/// (plain JSON or SSE stream decoded per WHATWG §9.2.6).
pub(super) fn extract_handshake_frame(body: &[u8], is_sse: bool) -> Option<serde_json::Value> {
    if !is_sse {
        return serde_json::from_slice(body).ok();
    }
    let mut decoder = sse::SseDecoder::new(body.len().saturating_add(16));
    let _ = decoder.feed(body);
    decoder.finish();
    while let Some(ev) = decoder.next_event() {
        if let Some(data) = ev.data
            && !data.trim().is_empty()
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&data)
        {
            return Some(val);
        }
    }
    None
}
