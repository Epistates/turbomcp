use super::*;

/// Maximum length in bytes of a sanitized non-JSON error body snippet attached
/// to [`HttpFailure::message`].
const MAX_ERROR_SNIPPET_BYTES: usize = 512;

/// How long to wait for the terminating chunked EOF after receiving the final
/// JSON-RPC response event on a POST SSE stream so hyper can return the
/// HTTP/1.1 connection to the keep-alive pool.
const SSE_EOF_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

/// Read an HTTP response body up to `max_bytes` within `timeout`, rejecting
/// upfront if `Content-Length` already exceeds `max_bytes`.
pub(super) async fn bounded_body_with_limit(
    mut response: reqwest::Response,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err("HTTP body limit exceeded".into());
    }
    tokio::time::timeout(timeout, async {
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            if chunk.len() > max_bytes.saturating_sub(body.len()) {
                return Err("HTTP body limit exceeded".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| "HTTP body deadline exceeded".to_owned())?
}

pub(super) async fn bounded_body(
    response: reqwest::Response,
    limits: &HttpClientLimits,
) -> Result<Vec<u8>, String> {
    bounded_body_with_limit(response, limits.max_response_bytes, limits.body_timeout).await
}

/// Produce a bounded, single-line UTF-8 preview of a non-JSON error body
/// (capped at [`MAX_ERROR_SNIPPET_BYTES`] bytes with control characters escaped
/// so untrusted bodies cannot forge log lines or inject terminal escapes).
pub(super) fn sanitize_error_snippet(bytes: &[u8]) -> Option<String> {
    let trimmed = bytes.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    let decoded = String::from_utf8_lossy(trimmed);
    let mut out = String::with_capacity(decoded.len().min(MAX_ERROR_SNIPPET_BYTES));
    for ch in decoded.chars() {
        if ch.is_control() {
            let escaped: String = ch.escape_default().collect();
            if out.len() + escaped.len() > MAX_ERROR_SNIPPET_BYTES {
                break;
            }
            out.push_str(&escaped);
        } else {
            let len = ch.len_utf8();
            if out.len() + len > MAX_ERROR_SNIPPET_BYTES {
                break;
            }
            out.push(ch);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Entry point for `fuzz/`: peer bytes, split into chunks as the network
/// would, through the fused WHATWG SSE decoder and event limit to JSON-RPC
/// frames. Compiled only under `cfg(fuzzing)`; not API.
#[cfg(fuzzing)]
pub async fn fuzz_sse(chunks: Vec<Vec<u8>>, max_bytes: usize) -> Vec<String> {
    let stream = futures::stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<_, std::io::Error>(bytes::Bytes::from(c))),
    );
    let events = sse::SseStream::new(stream, max_bytes);
    events
        .take_while(|e| futures::future::ready(e.is_ok()))
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|event| event.data)
        .map(|data| {
            let _ = serde_json::from_str::<JsonRpcMessage>(&data);
            data
        })
        .collect()
}

/// How the final response to a POSTed request is handed back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliveryMode {
    /// Delivered through `shared.inbound_tx` to the connection actor.
    Channel,
    /// Returned directly to the caller's Tokio task ([`HttpDirectRequester`]).
    Direct,
}

/// POST `msg` and feed whatever comes back into the inbound channel.
///
/// `cancel` is present for requests: its token fires when the caller abandons
/// the request, which drops the `pump` future and with it the response stream —
/// the disconnect a server reads as cancellation. The registration is cleared
/// on every exit path, so the map holds only in-flight POSTs.
///
/// `slot` is released before the answer is handed over, never after: a caller
/// holding its response can send its next request at once, and releasing
/// after delivery let that request find the slot still taken and be refused.
pub(super) async fn post_and_pump(
    shared: Arc<Shared>,
    msg: JsonRpcMessage,
    version: Option<Cow<'static, str>>,
    mirrors: ParamHeaders,
    cancel: Option<(RequestId, CancellationToken)>,
    mut slot: Slot,
) {
    // The request id (if this is a request) so a failure can be reported to just
    // this caller as an error response rather than killing the connection.
    let request_id = match &msg {
        JsonRpcMessage::Request(r) => Some(r.id.clone()),
        _ => None,
    };
    // An answer to a server request (an elicitation, a sampled message) that
    // the server never receives leaves its handler waiting out its timeout.
    let answered = match &msg {
        JsonRpcMessage::Response(r) if r.error.is_none() => {
            r.id.clone().map(|id| (id, version.clone()))
        }
        _ => None,
    };

    let outcome = match &cancel {
        Some((_, token)) => tokio::select! {
            // Abandoned: drop the POST without synthesizing an answer. The
            // caller has already stopped waiting, and `Connection` has taken
            // its pending entry.
            () = token.cancelled() => None,
            result = pump_inner(&shared, msg, version, mirrors, &mut slot, DeliveryMode::Channel) => Some(result),
        },
        None => Some(
            pump_inner(
                &shared,
                msg,
                version,
                mirrors,
                &mut slot,
                DeliveryMode::Channel,
            )
            .await,
        ),
    };
    drop(slot);
    if let Some((id, _)) = &cancel {
        shared.finish_post(id);
    }
    let Some(result) = outcome else { return };

    if let Err(failure) = result {
        let message = match failure {
            PumpFailure::Failed(message) => message,
            PumpFailure::Http(http_failure) => {
                let message = http_failure.message.clone();
                if let Some(id) = &request_id {
                    shared
                        .failures
                        .insert(id.clone(), TransportFailure::Http(*http_failure));
                }
                message
            }
            PumpFailure::StreamLost => {
                if let Some(id) = &request_id {
                    shared
                        .failures
                        .insert(id.clone(), TransportFailure::StreamLost);
                }
                TransportFailure::StreamLost.to_string()
            }
            PumpFailure::InvalidFrame(bad) => {
                let _ = shared.deliver(Err(*bad), None).await;
                return;
            }
        };
        match request_id {
            Some(id) => {
                // Surface the failure to the one waiting caller. This is a
                // locally synthesized *transport* error, so it takes the
                // implementation-defined floor — the same code
                // `McpErrorKind::Transport` maps to.
                let resp = JsonRpcResponse::error(
                    id,
                    JsonRpcError {
                        code: turbomcp_core::codes::SERVER_ERROR,
                        message,
                        data: None,
                    },
                );
                let _ = shared
                    .inbound_tx
                    .send((Ok(JsonRpcMessage::Response(resp)), None))
                    .await;
            }
            // Nobody here waits on a notification or a response, but the
            // server may: an answer it refused (a `413` for a large sampled
            // image, say) is replaced by an error for the same request, so
            // its handler fails now instead of at its timeout.
            None => {
                tracing::warn!(error = %message, "the server did not accept a message");
                if let Some((id, version)) = answered {
                    let refusal = JsonRpcResponse::error(
                        id,
                        JsonRpcError {
                            code: turbomcp_core::codes::INTERNAL_ERROR,
                            message: format!(
                                "the client's answer could not be delivered: {message}"
                            ),
                            data: None,
                        },
                    );
                    let sent = pump_inner(
                        &shared,
                        JsonRpcMessage::Response(refusal),
                        version,
                        ParamHeaders::default(),
                        &mut None,
                        DeliveryMode::Channel,
                    )
                    .await;
                    if sent.is_err() {
                        tracing::warn!("the server did not accept the error in its place either");
                    }
                }
            }
        }
    }
}

/// Execute a single request POST directly on the caller's task, returning its
/// [`JsonRpcResponse`] without routing the answer through `shared.inbound_tx`.
pub(super) async fn pump_direct(
    shared: &Arc<Shared>,
    msg: JsonRpcMessage,
    version: Option<Cow<'static, str>>,
    mirrors: ParamHeaders,
    slot: &mut Slot,
) -> Result<JsonRpcResponse, PumpFailure> {
    match pump_inner(shared, msg, version, mirrors, slot, DeliveryMode::Direct).await? {
        Some(resp) => Ok(resp),
        None => Err(PumpFailure::StreamLost),
    }
}

/// The `requestId` a `notifications/cancelled` names, as a [`RequestId`].
/// A malformed notification names nothing and cancels nothing.
pub(super) fn cancelled_request_id(params: Option<&serde_json::Value>) -> Option<RequestId> {
    serde_json::from_value(params?.get("requestId")?.clone()).ok()
}

/// The fallible body of a POST + response pump. Errors are returned as
/// [`PumpFailure`] for [`post_and_pump`] or [`pump_direct`] to route.
async fn pump_inner(
    shared: &Arc<Shared>,
    msg: JsonRpcMessage,
    version: Option<Cow<'static, str>>,
    mirrors: ParamHeaders,
    slot: &mut Slot,
    mode: DeliveryMode,
) -> Result<Option<JsonRpcResponse>, PumpFailure> {
    let body = serde_json::to_string(&msg).map_err(|e| format!("encode failed: {e}"))?;

    let mut req = shared
        .http
        .post(&shared.url)
        .header(ACCEPT, "application/json, text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .body(body);
    // The session header is applied per *attempt*, not baked into the
    // template: a 404 means the session is gone, and the retry after
    // re-handshaking has to carry the new id rather than the dead one.
    // `MCP-Protocol-Version` is required on every POST (both versions'
    // transports specs; on `2025-11-25` from the first post-`initialize`
    // request onward — the handshake itself negotiates in-band).
    if let Some(v) = &version {
        req = req.header(headers::PROTOCOL_VERSION, v.as_ref());
    }
    // The draft's standard request headers mirror body fields for
    // intermediaries: `Mcp-Method` on every request POST, `Mcp-Name` for
    // `tools/call`/`resources/read`/`prompts/get` and the Tasks extension's
    // `tasks/*` (its task id, for routing). `2025-11-25` doesn't define them.
    let is_draft = version
        .as_deref()
        .is_some_and(|v| ProtocolVersion::from_wire(v) == ProtocolVersion::V2026_07_28);
    let is_initialize =
        matches!(&msg, JsonRpcMessage::Request(r) if r.method == request::INITIALIZE);
    let is_discover = matches!(&msg, JsonRpcMessage::Request(r) if r.method == request::DISCOVER);

    if is_draft && let JsonRpcMessage::Request(r) = &msg {
        req = req.header(headers::MCP_METHOD, &r.method);
        if let Some(field) = mcp_headers::routing_name_field(&r.method)
            && let Some(value) = r
                .params
                .as_ref()
                .and_then(|p| p.get(field))
                .and_then(serde_json::Value::as_str)
        {
            req = req.header(headers::MCP_NAME, mcp_headers::encode_value(value));
        }
    }
    for (name, value) in mirrors.0 {
        req = req.header(format!("{}{name}", headers::MCP_PARAM_PREFIX), value);
    }

    let mut req = Some(req);
    let mut attempts = 0;
    let (resp, post_session) = loop {
        let auth = match &shared.bearer {
            Some(source) => source.authorize_request("POST", &shared.url).await,
            None => None,
        };
        // Never attach `Mcp-Session-Id` on stateless `2026-07-28`, `initialize`,
        // or `server/discover`.
        let sent_session = if is_draft || is_initialize || is_discover {
            None
        } else {
            shared.session.lock().clone()
        };
        // Skip cloning the request builder (headers, URL, body) when neither
        // auth challenges nor session 404 recovery can retry this POST.
        let can_retry = shared.bearer.is_some() || sent_session.is_some();
        let mut attempt = if can_retry {
            req.as_ref()
                .and_then(reqwest::RequestBuilder::try_clone)
                .ok_or("HTTP request cannot be retried")?
        } else {
            req.take().ok_or("HTTP request cannot be retried")?
        };
        if let Some(auth) = &auth {
            attempt = apply_request_auth(attempt, auth)?;
        }
        if let Some(sid) = &sent_session {
            attempt = attempt.header(headers::SESSION_ID, sid);
        }
        let resp = attempt
            .send()
            .await
            // A reqwest error names its URL, query and userinfo included, and an
            // endpoint URL may carry a credential, so errors are shown without it.
            .map_err(|e| format!("request failed: {}", e.without_url()))?;
        let status = resp.status();
        let resp_dpop_nonce = dpop_nonce(resp.headers());
        if status.is_success() {
            if let (Some(source), Some(nonce)) = (&shared.bearer, resp_dpop_nonce.as_deref()) {
                source.on_dpop_nonce(&shared.url, nonce).await;
            }
            break (resp, sent_session);
        }
        let www_authenticate = www_authenticate(resp.headers());
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = bounded_body_with_limit(
            resp,
            shared.limits.max_error_response_bytes,
            shared.limits.body_timeout,
        )
        .await;
        let rpc = body
            .as_ref()
            .ok()
            .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
            .and_then(|v| v.get("error").cloned())
            .and_then(|v| serde_json::from_value(v).ok());
        let mut message = format!("http status {status}");
        if rpc.is_none()
            && let Ok(bytes) = &body
            && let Some(snippet) = sanitize_error_snippet(bytes)
        {
            message = format!("{message}: {snippet}");
        }
        // "When a client receives HTTP 404 in response to a request containing
        // an `Mcp-Session-Id`, it MUST start a new session by sending a new
        // `InitializeRequest` without a session ID attached."
        // An answer to the server's request belongs to the session that
        // asked: the next one never asked it, and the same id there may be
        // another request. The recovery that sends it there is skipped.
        if status.as_u16() == 404
            && sent_session.is_some()
            && matches!(msg, JsonRpcMessage::Response(_))
        {
            tracing::debug!("an answer to a request from an expired session; dropped");
            return Ok(None);
        }
        if status.as_u16() == 404 && sent_session.is_some() && attempts < 3 {
            match recover_session(shared, sent_session.as_deref()).await {
                Ok(true) => {
                    attempts += 1;
                    continue;
                }
                // Nothing to replay: this connection never ran a handshake, so
                // the 404 is the answer.
                Ok(false) => {}
                Err(e) => {
                    message = format!("{message}: session expired, re-initialize failed: {e}")
                }
            }
        }
        if matches!(status.as_u16(), 401 | 403)
            && attempts < 3
            && let Some(source) = &shared.bearer
        {
            match source
                .on_http_challenge(
                    status.as_u16(),
                    www_authenticate.as_deref(),
                    resp_dpop_nonce.as_deref(),
                    &shared.url,
                    auth.as_ref().map(|a| a.token.as_str()),
                )
                .await
            {
                Ok(true) => {
                    attempts += 1;
                    continue;
                }
                Ok(false) => {}
                Err(error) => message = format!("{message}: authorization failed: {error}"),
            }
        }
        if matches!(msg, JsonRpcMessage::Request(_)) {
            let mut failure = HttpFailure::new(status.as_u16(), message);
            failure.rpc = rpc;
            failure.www_authenticate = www_authenticate;
            failure.retry_after = retry_after;
            return Err(PumpFailure::Http(Box::new(failure)));
        }
        return Err(PumpFailure::Failed(message));
    };

    let response_session = resp
        .headers()
        .get(headers::SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    // Never persist `Mcp-Session-Id` on stateless `2026-07-28` or `server/discover`.
    // For `initialize`, defer persisting `Mcp-Session-Id` until the response
    // body is decoded and confirmed to be a success negotiating a stateful
    // version (prevents retaining a rejected session or opening a forbidden
    // GET stream on `2026-07-28`).
    let mut pending_init_session = None;
    if is_draft || is_discover {
        if is_draft {
            *shared.session.lock() = None;
        }
    } else if is_initialize {
        pending_init_session = response_session;
    } else if let Some(sid) = response_session {
        *shared.session.lock() = Some(sid);
    }

    let stateful = !is_draft
        && !is_discover
        && (version
            .as_deref()
            .map(ProtocolVersion::from_wire)
            .is_some_and(|v| v.is_stateful())
            || shared.session.lock().is_some());
    if stateful && !is_initialize {
        ensure_listening(shared).await;
    }

    let is_sse = is_event_stream(resp.headers());

    if is_sse {
        pump_sse(
            shared,
            resp,
            &msg,
            stateful && !is_draft,
            version.as_deref(),
            pending_init_session,
            post_session.as_deref(),
            slot,
            mode,
        )
        .await
    } else {
        // A JSON response or negotiated batch. A 202 may have no body.
        let text = String::from_utf8(bounded_body(resp, &shared.limits).await?)
            .map_err(|e| e.to_string())?;
        if text.trim().is_empty() {
            // Nothing to wait for after a notification or a response; a
            // request with no answer would otherwise hang until its timeout.
            return if matches!(msg, JsonRpcMessage::Request(_)) {
                Err(PumpFailure::StreamLost)
            } else {
                Ok(None)
            };
        }
        let frames = frames(&text, version.as_deref())?;
        let mut unanswered = matches!(msg, JsonRpcMessage::Request(_));
        let mut direct_answer = None;
        slot.take();
        for mut frame in frames {
            let Some(answers) = post_member(&mut frame, &msg, !unanswered) else {
                continue;
            };
            if answers {
                unanswered = false;
                if let Ok(answer) = &frame
                    && apply_initialize_answer(shared, &msg, answer, pending_init_session.take())
                {
                    ensure_listening(shared).await;
                }
                if mode == DeliveryMode::Direct {
                    match frame {
                        Ok(JsonRpcMessage::Response(r)) => direct_answer = Some(r),
                        Err(bad) => return Err(PumpFailure::InvalidFrame(Box::new(bad))),
                        Ok(_) => {}
                    }
                    continue;
                }
            }
            if !shared.deliver(frame, None).await {
                return Ok(direct_answer);
            }
        }
        if unanswered {
            return Err(PumpFailure::Failed(
                "the server's JSON answer was not this request's response".into(),
            ));
        }
        Ok(direct_answer)
    }
}

/// Validate the batch framing before delivery, then decode members on
/// demand. Single-message POST failures still belong to the POST itself.
fn frames<'a>(
    text: &'a str,
    version: Option<&str>,
) -> Result<impl Iterator<Item = Result<JsonRpcMessage, InvalidFrame>> + 'a, String> {
    use turbomcp_core::codec::{SerdeJsonCodec, batch_spans, decode_message};
    let bytes = text.as_bytes();
    let (single, spans) = match batch_spans(bytes, version) {
        Some(result) => (None, result.map_err(|error| error.to_string())?),
        None => (
            Some(Ok(
                serde_json::from_str(text).map_err(|e| format!("json decode failed: {e}"))?
            )),
            Default::default(),
        ),
    };
    Ok(single
        .into_iter()
        .chain(spans.map(move |span| decode_message(&SerdeJsonCodec, &bytes[span]))))
}

/// Classify a POST member. A response can only belong to that POST, and
/// only the first answer counts. A malformed response with a readable id
/// finishes its request as a decode failure. Server requests and notifications
/// use a separate id space. `None` means the member must not be forwarded.
fn post_member(
    frame: &mut Result<JsonRpcMessage, InvalidFrame>,
    request: &JsonRpcMessage,
    finished: bool,
) -> Option<bool> {
    let (id, idless_error) = match frame {
        Ok(JsonRpcMessage::Response(r)) => (&mut r.id, r.error.is_some()),
        Err(bad) if bad.is_response => (&mut bad.id, false),
        _ => return Some(false),
    };
    let JsonRpcMessage::Request(q) = request else {
        return None;
    };
    if finished {
        return None;
    }
    match (&q.id, id.as_ref()) {
        // A server unable to read the id may still answer with an error.
        (_, None) if idless_error => *id = Some(q.id.clone()),
        // Preserve the client's tolerance of integers echoed as strings.
        (RequestId::Number(n), Some(RequestId::String(s))) if s.parse::<i64>() == Ok(*n) => {
            *id = Some(q.id.clone());
        }
        (expected, Some(actual)) if expected == actual => {}
        _ => return None,
    }
    Some(true)
}

/// Inspect an `initialize` answer: record its negotiated protocol version,
/// commit `pending_session` ONLY on a non-error response negotiating a
/// stateful version, clear any session on `2026-07-28`, and return whether the
/// caller should open the standalone `GET` SSE stream.
fn apply_initialize_answer(
    shared: &Shared,
    sent: &JsonRpcMessage,
    frame: &JsonRpcMessage,
    pending_session: Option<String>,
) -> bool {
    let (JsonRpcMessage::Request(q), JsonRpcMessage::Response(r)) = (sent, frame) else {
        return false;
    };
    if q.method != request::INITIALIZE || r.id.as_ref() != Some(&q.id) {
        return false;
    }
    // Never persist a session id or open a standalone GET stream when
    // `initialize` returned a JSON-RPC error.
    if r.error.is_some() {
        return false;
    }
    let Some(version) = r
        .result
        .as_ref()
        .and_then(|result| result.get("protocolVersion"))
        .and_then(serde_json::Value::as_str)
    else {
        return false;
    };
    shared.version.set_str(version);
    if ProtocolVersion::from_wire(version).is_stateful() {
        if let Some(sid) = pending_session {
            *shared.session.lock() = Some(sid);
        }
        true
    } else {
        *shared.session.lock() = None;
        false
    }
}

/// Open the standalone server→client stream, once per connection, and hold
/// the caller until the server has answered it — so a client handed back from
/// the handshake always has a stream behind it.
pub(super) async fn ensure_listening(shared: &Arc<Shared>) {
    if shared.listening.swap(true, Ordering::AcqRel) {
        return;
    }
    let listen_shared = Arc::clone(shared);
    shared.tasks.spawn(async move {
        tokio::select! {
            () = listen_shared.shutdown.cancelled() => {}
            () = listen_shared.inbound_tx.closed() => {}
            () = listen(Arc::clone(&listen_shared)) => {}
        }
    });
    await_stream_ready(shared).await;
}

/// Resume a closed legacy response stream without replaying its POST. The
/// surrounding request task owns cancellation, admission, and the deadline.
#[allow(clippy::too_many_arguments)]
async fn pump_sse(
    shared: &Arc<Shared>,
    mut response: reqwest::Response,
    request: &JsonRpcMessage,
    stateful: bool,
    version: Option<&str>,
    mut pending_init_session: Option<String>,
    post_session: Option<&str>,
    slot: &mut Slot,
    mode: DeliveryMode,
) -> Result<Option<JsonRpcResponse>, PumpFailure> {
    const MAX_RESUME_FAILURES: u32 = 8;
    let mut cursor: Option<String> = None;
    let mut retry = DEFAULT_SSE_RETRY;
    let mut resume_failures = 0u32;
    loop {
        let mut events = sse::sse_from_response(response, shared.limits.max_response_bytes);
        let mut stream_err: Option<String> = None;
        loop {
            let next_ev = match shared.limits.sse_idle_timeout {
                Some(idle) => match tokio::time::timeout(idle, events.next()).await {
                    Ok(ev) => ev,
                    Err(_) => {
                        stream_err = Some(format!("sse stream idle for {idle:?}"));
                        break;
                    }
                },
                None => events.next().await,
            };
            let Some(event) = next_ev else {
                break;
            };
            let event = match event {
                Ok(event) => event,
                Err(e) => {
                    let resumable = e.is_connection_drop();
                    let message = format!("sse stream error: {e}");
                    if !resumable {
                        return Err(message.into());
                    }
                    stream_err = Some(message);
                    break;
                }
            };
            // Update `cursor` only when this block carried an `id:` field —
            // clearing it to `None` on empty `id:` / bare `id` (WHATWG §9.2.6),
            // while preserving the existing resume cursor across `retry:`-only
            // control/polling events on resumed streams.
            if event.id_set {
                cursor = event.id;
            }
            if let Some(delay) = event.retry {
                retry = delay.max(MIN_SSE_RETRY);
            }
            let Some(data) = event.data else {
                continue; // data-less control block (`id:` / `retry:` applied)
            };
            if data.is_empty() || (!event.event.is_empty() && event.event != "message") {
                continue;
            }
            // A message got through: the stream works again. (The priming
            // event every resumed stream opens with, empty, proves nothing.)
            resume_failures = 0;
            let frames = frames(&data, version)?;
            let mut finished = false;
            let mut direct_answer = None;
            for mut frame in frames {
                let Some(answers) = post_member(&mut frame, request, finished) else {
                    continue;
                };
                if answers {
                    finished = true;
                    if let Ok(answer) = &frame
                        && apply_initialize_answer(
                            shared,
                            request,
                            answer,
                            pending_init_session.take(),
                        )
                    {
                        ensure_listening(shared).await;
                    }
                    slot.take();
                    if mode == DeliveryMode::Direct {
                        match frame {
                            Ok(JsonRpcMessage::Response(r)) => direct_answer = Some(r),
                            Err(bad) => return Err(PumpFailure::InvalidFrame(Box::new(bad))),
                            Ok(_) => {}
                        }
                        continue;
                    }
                }
                // SEP-2260: what arrives on a request's stream belongs to it.
                let related = match request {
                    JsonRpcMessage::Request(q) => Some(q.id.clone()),
                    _ => None,
                };
                if !shared.deliver(frame, related).await {
                    return Ok(direct_answer);
                }
            }
            if finished {
                // Drain the terminating chunked EOF so hyper can return the
                // HTTP/1.1 connection to the keep-alive pool.
                let deadline = tokio::time::Instant::now() + SSE_EOF_DRAIN_TIMEOUT;
                while matches!(
                    tokio::time::timeout_at(deadline, events.next()).await,
                    Ok(Some(_))
                ) {}
                return Ok(direct_answer);
            }
        }
        // Only legacy request streams carrying a replay cursor are resumable.
        // Anything else that ends here has lost its response — unless there was
        // none to wait for.
        let Some(id) = cursor
            .as_deref()
            .filter(|_| stateful && matches!(request, JsonRpcMessage::Request(_)))
        else {
            // A request's stream that broke at the transport, or ended, without
            // its response lost it (the caller may re-issue it under a new id);
            // a notification's or response's had nothing to wait for.
            return if matches!(request, JsonRpcMessage::Request(_)) {
                Err(PumpFailure::StreamLost)
            } else if let Some(err) = stream_err {
                Err(err.into())
            } else {
                Ok(None)
            };
        };
        if let Some(err) = stream_err {
            resume_failures = resume_failures.saturating_add(1);
            if resume_failures > MAX_RESUME_FAILURES {
                return Err(err.into());
            }
        }
        // "Clients MUST respect the `retry` field", however long: the call's
        // own timeout bounds the wait. Apply backoff on consecutive errors.
        let backoff = |failures: u32| {
            if failures > 0 {
                retry
                    .saturating_mul(1 << failures.min(5))
                    .min(MAX_SSE_RETRY.max(retry))
            } else {
                retry
            }
        };
        tokio::time::sleep(backoff(resume_failures)).await;
        let mut auth_attempts = 0u8;
        response = loop {
            let auth = match &shared.bearer {
                Some(source) => source.authorize_request("GET", &shared.url).await,
                None => None,
            };
            let mut get = shared
                .http
                .get(&shared.url)
                .header(ACCEPT, "text/event-stream")
                .header(headers::LAST_EVENT_ID, id);
            let current_session = if stateful {
                shared.session.lock().clone()
            } else {
                None
            };
            if let Some(sid) = &current_session {
                get = get.header(headers::SESSION_ID, sid);
            }
            if let Some(version) = version {
                get = get.header(headers::PROTOCOL_VERSION, version);
            }
            if let Some(auth) = &auth {
                get = apply_request_auth(get, auth)?;
            }
            let resp = match tokio::time::timeout(shared.limits.header_timeout, get.send()).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    let failure = format!("SSE resume failed: {}", e.without_url());
                    resume_failures = resume_failures.saturating_add(1);
                    if resume_failures > MAX_RESUME_FAILURES {
                        return Err(failure.into());
                    }
                    tokio::time::sleep(backoff(resume_failures)).await;
                    continue;
                }
                Err(_) => {
                    let failure = format!(
                        "SSE resume timed out after {:?}",
                        shared.limits.header_timeout
                    );
                    resume_failures = resume_failures.saturating_add(1);
                    if resume_failures > MAX_RESUME_FAILURES {
                        return Err(failure.into());
                    }
                    tokio::time::sleep(backoff(resume_failures)).await;
                    continue;
                }
            };
            let status = resp.status();
            let resp_dpop_nonce = dpop_nonce(resp.headers());
            if status.is_success() {
                if let (Some(source), Some(nonce)) = (&shared.bearer, resp_dpop_nonce.as_deref()) {
                    source.on_dpop_nonce(&shared.url, nonce).await;
                }
                break resp;
            }
            if status == reqwest::StatusCode::NOT_FOUND && stateful {
                // If the session is still the one this POST used, heal the
                // session immediately so subsequent requests don't hit another
                // 404 before recovery begins.
                if let Some(sid) = post_session
                    && shared.session.lock().as_deref() == Some(sid)
                {
                    let _ = recover_session(shared, Some(sid)).await;
                }
                return Err(PumpFailure::StreamLost);
            }
            // A server or proxy that's restarting or busy answers the resume
            // like this for a while; anything else won't change on a retry.
            if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
                resume_failures = resume_failures.saturating_add(1);
                if resume_failures > MAX_RESUME_FAILURES {
                    return Err(format!("SSE resume refused: {status}").into());
                }
                let retry_after = resp
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|secs| Duration::from_secs(secs.min(120)));
                let wait = retry_after.map_or_else(
                    || backoff(resume_failures),
                    |ra| ra.max(backoff(resume_failures)),
                );
                tokio::time::sleep(wait).await;
                continue;
            }
            if matches!(status.as_u16(), 401 | 403)
                && auth_attempts < 3
                && let Some(source) = &shared.bearer
            {
                let challenge = www_authenticate(resp.headers());
                if matches!(
                    source
                        .on_http_challenge(
                            status.as_u16(),
                            challenge.as_deref(),
                            resp_dpop_nonce.as_deref(),
                            &shared.url,
                            auth.as_ref().map(|a| a.token.as_str()),
                        )
                        .await,
                    Ok(true)
                ) {
                    auth_attempts += 1;
                    continue;
                }
            }
            return Err(format!("SSE resume refused: {status}").into());
        };
        if !is_event_stream(response.headers()) {
            return Err("SSE resume returned a non-SSE response".into());
        }
    }
}

/// Hold open the standalone server→client SSE stream: `GET` on the MCP
/// endpoint, re-opened for as long as the connection lives.
pub(super) async fn listen(shared: Arc<Shared>) {
    let mut last_event_id: Option<String> = None;
    let mut retry = DEFAULT_SSE_RETRY;
    // Consecutive refusals, for backoff: a GET the server keeps rejecting used
    // to be re-sent every second for the life of the client.
    let mut refusals = 0u32;
    let mut session_watch = shared.session_changed.subscribe();

    loop {
        // The connection actor has gone; nobody is left to receive.
        if shared.inbound_tx.is_closed() {
            return;
        }
        let current_version = shared.version.get();
        if current_version
            .as_deref()
            .is_some_and(|v| ProtocolVersion::from_wire(v) == ProtocolVersion::V2026_07_28)
        {
            let _ = shared.stream_ready.send(true);
            return;
        }
        // Mark current session generation seen before dialing.
        let _ = session_watch.borrow_and_update();

        let mut req = shared
            .http
            .get(&shared.url)
            .header(ACCEPT, "text/event-stream");
        let sent_session = shared.session.lock().clone();
        if let Some(sid) = &sent_session {
            req = req.header(headers::SESSION_ID, sid);
        }
        if let Some(v) = &current_version {
            req = req.header(headers::PROTOCOL_VERSION, v.as_ref());
        }
        if let Some(id) = &last_event_id {
            req = req.header(headers::LAST_EVENT_ID, id);
        }

        // Kept, so a challenge can say which token it refused.
        let auth = match &shared.bearer {
            Some(source) => source.authorize_request("GET", &shared.url).await,
            None => None,
        };
        if let Some(auth) = &auth {
            match apply_request_auth(req, auth) {
                Ok(authed) => req = authed,
                Err(error) => {
                    tracing::debug!(%error, "standalone sse stream: invalid authorization header");
                    return;
                }
            }
        }
        let outcome = match tokio::time::timeout(shared.limits.header_timeout, req.send()).await {
            Ok(res) => res,
            Err(_) => {
                let _ = shared.stream_ready.send(true);
                refusals = refusals.saturating_add(1);
                tracing::debug!("standalone stream GET timed out waiting for headers; retrying");
                tokio::time::sleep(
                    retry
                        .saturating_mul(1 << refusals.min(5))
                        .min(MAX_SSE_RETRY.max(retry)),
                )
                .await;
                continue;
            }
        };
        // The server has answered the GET, one way or another: the stream is
        // up, or it has said it offers none. Either resolves what
        // `connect_http` is waiting on. Setting it repeatedly on reconnects
        // is harmless — it is already `true`.
        let _ = shared.stream_ready.send(true);
        match outcome {
            Ok(resp) if resp.status().is_success() && !is_event_stream(resp.headers()) => {
                // A `200` that isn't a stream is no stream; reconnecting to it
                // at the server's `retry` forever was a request a second.
                refusals = refusals.saturating_add(1);
                tracing::debug!("standalone stream answered without an event stream; retrying");
            }
            Ok(resp) if resp.status().is_success() => {
                if let (Some(source), Some(nonce)) =
                    (&shared.bearer, dpop_nonce(resp.headers()).as_deref())
                {
                    source.on_dpop_nonce(&shared.url, nonce).await;
                }
                // The backoff resets once the stream delivers something: one
                // that opens and ends at once is as good as a refusal.
                let mut delivered = false;
                let mut rotated = false;
                let mut events = sse::sse_from_response(resp, shared.limits.max_response_bytes);
                loop {
                    let next_ev = tokio::select! {
                        biased;
                        changed = session_watch.changed() => {
                            if changed.is_ok() {
                                // Session rotated via POST recovery: reconnect
                                // immediately on the new session without stale
                                // `Last-Event-ID`.
                                last_event_id = None;
                                rotated = true;
                            }
                            break;
                        }
                        ev = async {
                            match shared.limits.sse_idle_timeout {
                                Some(idle) => tokio::time::timeout(idle, events.next()).await.ok().flatten(),
                                None => events.next().await,
                            }
                        } => ev,
                    };
                    let Some(event) = next_ev else {
                        break;
                    };
                    let event = match event {
                        Ok(event) => event,
                        Err(e) => {
                            // Resuming after an event that can't be read
                            // would replay it, and fail on it, every time:
                            // what the server sends after it would never
                            // arrive. Start again from what's new.
                            if !e.is_connection_drop() {
                                tracing::warn!(
                                    error = %e,
                                    "standalone stream event unreadable; reconnecting without replay"
                                );
                                last_event_id = None;
                            }
                            break;
                        }
                    };
                    if !delivered {
                        delivered = true;
                        refusals = 0;
                    }
                    // Always update `last_event_id` (clears on empty `id:` / bare `id`).
                    if event.id_set {
                        last_event_id = event.id;
                    }
                    if let Some(server_retry) = event.retry {
                        retry = server_retry.max(MIN_SSE_RETRY);
                    }
                    let Some(data) = event.data else {
                        continue; // data-less control block (`id:` / `retry:` applied)
                    };
                    if data.is_empty() || (!event.event.is_empty() && event.event != "message") {
                        continue; // keep-alive / priming / non-message event
                    }
                    let ver = shared.version.get();
                    let decoded = frames(&data, ver.as_deref());
                    match decoded {
                        Ok(members) => {
                            for frame in members {
                                // A standalone GET only carries messages the
                                // server originates. Even an id-less error
                                // might otherwise settle an unrelated POST.
                                if matches!(&frame, Ok(JsonRpcMessage::Response(_)))
                                    || matches!(&frame, Err(bad) if bad.is_response)
                                {
                                    continue;
                                }
                                if !shared.deliver(frame, None).await {
                                    return;
                                }
                            }
                        }
                        // One malformed frame is not a reason to abandon the
                        // only channel the server has for reaching us.
                        Err(e) => {
                            tracing::debug!(error = %e, "standalone sse frame decode failed");
                        }
                    }
                }
                if rotated {
                    continue;
                }
                if !delivered {
                    refusals = refusals.saturating_add(1);
                }
            }
            Ok(resp) => {
                let status = resp.status();
                if matches!(status.as_u16(), 405 | 501) {
                    tracing::debug!(%status, "server does not offer a standalone sse stream");
                    return;
                }
                if matches!(status.as_u16(), 400 | 404) && last_event_id.take().is_some() {
                    continue;
                }
                if matches!(status.as_u16(), 401 | 403)
                    && let Some(source) = &shared.bearer
                {
                    let challenge = www_authenticate(resp.headers());
                    let resp_dpop_nonce = dpop_nonce(resp.headers());
                    match source
                        .on_http_challenge(
                            status.as_u16(),
                            challenge.as_deref(),
                            resp_dpop_nonce.as_deref(),
                            &shared.url,
                            auth.as_ref().map(|a| a.token.as_str()),
                        )
                        .await
                    {
                        Ok(true) if refusals < 2 => {
                            refusals = refusals.saturating_add(1);
                            continue;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::debug!(%error, "standalone sse stream: authorization failed");
                        }
                    }
                }
                if status.as_u16() == 404 && sent_session.is_some() {
                    match recover_session(&shared, sent_session.as_deref()).await {
                        Ok(true) if refusals == 0 => {
                            refusals = 1;
                            continue;
                        }
                        Ok(true) => {}
                        Ok(false) => {}
                        Err(e) => {
                            tracing::debug!(error = %e, "standalone sse stream: session recovery failed");
                        }
                    }
                }
                refusals = refusals.saturating_add(1);
                tracing::debug!(%status, "standalone sse stream rejected; retrying");
            }
            Err(e) => {
                refusals = refusals.saturating_add(1);
                tracing::debug!(error = %e.without_url(), "standalone sse stream failed; retrying");
            }
        }

        // Never sooner than the server asked; longer the more it refuses, up
        // to `MAX_SSE_RETRY` or the server's own delay.
        let backoff = retry
            .saturating_mul(1 << refusals.min(5))
            .min(MAX_SSE_RETRY.max(retry));
        tokio::time::sleep(backoff).await;
    }
}

/// Resolve the `MCP-Protocol-Version` header value for `msg`: the revision
/// the client says it goes out under, else the body's `_meta` protocol version
/// (draft requests), else the last version seen on this connection (covers
/// responses to server requests, which the client sends without one).
///
/// Uses [`VersionSlot`] (`AtomicU8` for all known protocol versions) so
/// steady-state POSTs perform zero mutex acquisitions and zero `String`
/// allocations.
pub(super) fn resolve_protocol_version(
    msg: &JsonRpcMessage,
    explicit: Option<ProtocolVersion>,
    shared: &Shared,
) -> Option<Cow<'static, str>> {
    // `initialize` *is* the negotiation: nothing has been agreed yet, so it
    // carries no version header and forgets any it inherited.
    if matches!(msg, JsonRpcMessage::Request(r) if r.method == request::INITIALIZE) {
        shared.version.clear();
        return None;
    }
    let resolved = if let Some(v) = explicit {
        Some(shared.version.set_protocol_version(&v))
    } else if let Some(v) = match msg {
        JsonRpcMessage::Request(r) => r.params.as_ref(),
        JsonRpcMessage::Notification(n) => n.params.as_ref(),
        JsonRpcMessage::Response(_) => None,
    }
    .and_then(|p| p.get("_meta"))
    .and_then(|m| m.get(turbomcp_core::meta::keys::PROTOCOL_VERSION))
    .and_then(serde_json::Value::as_str)
    {
        Some(shared.version.set_str(v))
    } else {
        shared.version.get()
    };
    if resolved
        .as_deref()
        .is_some_and(|v| ProtocolVersion::from_wire(v) == ProtocolVersion::V2026_07_28)
    {
        // Stateless revision has no session id; clear any stale one.
        let mut session = shared.session.lock();
        if session.is_some() {
            *session = None;
        }
    }
    resolved
}

/// Hold the handshake response until the standalone server→client stream has
/// been established (or the server has said it offers none).
pub(super) async fn await_stream_ready(shared: &Arc<Shared>) {
    let mut ready = shared.stream_ready.subscribe();
    if *ready.borrow() {
        return;
    }
    match tokio::time::timeout(STREAM_READY_TIMEOUT, ready.changed()).await {
        Ok(Ok(())) => {}
        // The sender is gone, so no stream is coming; nothing to wait for.
        Ok(Err(_closed)) => {}
        Err(_elapsed) => tracing::debug!(
            "standalone sse stream not established within {STREAM_READY_TIMEOUT:?}; \
             continuing without it"
        ),
    }
}
