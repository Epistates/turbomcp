use super::*;

pub(super) async fn bounded_body(
    mut response: reqwest::Response,
    limits: &HttpClientLimits,
) -> Result<Vec<u8>, String> {
    tokio::time::timeout(limits.body_timeout, async {
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            if chunk.len() > limits.max_response_bytes.saturating_sub(body.len()) {
                return Err("HTTP body limit exceeded".into());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| "HTTP body deadline exceeded".to_owned())?
}
pub(super) fn bounded_sse(
    response: reqwest::Response,
    max_bytes: usize,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> {
    bounded_events(
        response
            .bytes_stream()
            .map(|chunk| chunk.map_err(|e| std::io::Error::other(e.without_url()))),
        max_bytes,
    )
}

/// What [`bounded_events`] ends a stream with. A resume replays the event
/// that was too large, so a stream that ends this way is never resumed.
#[derive(Debug)]
pub(super) struct EventTooLarge;

impl std::fmt::Display for EventTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SSE event limit exceeded")
    }
}

impl std::error::Error for EventTooLarge {}

/// Whether a stream failed because its connection dropped, so resuming from
/// the last event seen is worth it. An event too large, or one that isn't
/// UTF-8 or SSE, comes back the same on every replay.
fn connection_dropped(error: &eventsource_stream2::EventStreamError<std::io::Error>) -> bool {
    error.as_transport().is_some_and(|io| {
        !io.get_ref()
            .is_some_and(|inner| inner.is::<EventTooLarge>())
    })
}

/// Cap each SSE event at `max_bytes`: the count restarts at every blank line
/// (an event boundary), so a long stream of small events is fine and one
/// endless event is not.
pub(super) fn bounded_events(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>>,
    max_bytes: usize,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> {
    // The SSE parser handles a BOM in its first chunk. Reassemble only
    // a possible split prefix so HTTP chunk boundaries cannot hide field 1.
    const BOM: &[u8] = b"\xef\xbb\xbf";
    let mut prefix_len = 0;
    let mut started = false;
    let mut size = 0usize;
    let mut line_has_data = false;
    let mut prev_cr = false;
    stream.map(move |chunk| {
        let mut chunk = chunk?;
        for &b in &chunk {
            if size >= max_bytes {
                return Err(std::io::Error::other(EventTooLarge));
            }
            size += 1;
            if b == b'\n' {
                if !prev_cr {
                    if !line_has_data {
                        size = 0;
                    }
                    line_has_data = false;
                }
                prev_cr = false;
            } else if b == b'\r' {
                // Standalone CR is also an SSE line ending (WHATWG HTML §9.2.6).
                if !line_has_data {
                    size = 0;
                }
                line_has_data = false;
                prev_cr = true;
            } else {
                line_has_data = true;
                prev_cr = false;
            }
        }
        if !started && !chunk.is_empty() {
            if prefix_len + chunk.len() < BOM.len() && BOM[prefix_len..].starts_with(&chunk) {
                prefix_len += chunk.len();
                return Ok(bytes::Bytes::new());
            }
            if prefix_len != 0 {
                let mut first = bytes::BytesMut::with_capacity(prefix_len + chunk.len());
                first.extend_from_slice(&BOM[..prefix_len]);
                first.extend_from_slice(&chunk);
                chunk = first.freeze();
            }
            started = true;
        }
        Ok(chunk)
    })
}

#[tokio::test]
async fn sse_bom_is_safe_across_chunk_boundaries_and_counts_toward_the_limit() {
    let input = b"\xef\xbb\xbfdata: first\n\ndata: second\n\n";
    for split in 0..=input.len() {
        let chunks = [&input[..split], &[][..], &input[split..]];
        let stream = futures::stream::iter(chunks.map(|s| Ok(bytes::Bytes::from_static(s))));
        let mut events = bounded_events(stream, 16).eventsource();
        for data in ["first", "second"] {
            assert_eq!(events.next().await.unwrap().unwrap().data, data);
        }
        assert!(events.next().await.is_none());
    }
    let stream = futures::stream::iter(input.chunks(1).map(|s| Ok(bytes::Bytes::from_static(s))));
    let error = bounded_events(stream, 15)
        .eventsource()
        .next()
        .await
        .unwrap()
        .unwrap_err();
    assert!(!connection_dropped(&error));
    assert!(
        error
            .as_transport()
            .unwrap()
            .get_ref()
            .unwrap()
            .is::<EventTooLarge>()
    );
}

/// Entry point for `fuzz/`: peer bytes, split into chunks as the network
/// would, through the event limit and the SSE parser to JSON-RPC frames.
/// Compiled only under `cfg(fuzzing)`; not API.
#[cfg(fuzzing)]
pub async fn fuzz_sse(chunks: Vec<Vec<u8>>, max_bytes: usize) -> Vec<String> {
    let stream = futures::stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<_, std::io::Error>(bytes::Bytes::from(c))),
    );
    let events = bounded_events(stream, max_bytes).eventsource();
    events
        .take_while(|e| futures::future::ready(e.is_ok()))
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .filter_map(Result::ok)
        .map(|event| {
            let _ = serde_json::from_str::<JsonRpcMessage>(&event.data);
            event.data
        })
        .collect()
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
    version: Option<String>,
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
            result = pump(&shared, msg, version, mirrors, &mut slot) => Some(result),
        },
        None => Some(pump(&shared, msg, version, mirrors, &mut slot).await),
    };
    drop(slot);
    if let Some((id, _)) = &cancel {
        shared.finish_post(id);
    }
    let Some(result) = outcome else { return };

    if let Err(failure) = result {
        let message = match failure {
            PumpFailure::Failed(message) => message,
            PumpFailure::StreamLost => {
                if let Some(id) = &request_id {
                    shared
                        .failures
                        .lock()
                        .insert(id.clone(), TransportFailure::StreamLost);
                }
                TransportFailure::StreamLost.to_string()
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
                    let sent = pump(
                        &shared,
                        JsonRpcMessage::Response(refusal),
                        version,
                        ParamHeaders::default(),
                        &mut None,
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

/// The `requestId` a `notifications/cancelled` names, as a [`RequestId`].
/// A malformed notification names nothing and cancels nothing.
pub(super) fn cancelled_request_id(params: Option<&serde_json::Value>) -> Option<RequestId> {
    serde_json::from_value(params?.get("requestId")?.clone()).ok()
}

/// The fallible body of a POST + response pump. Errors are returned as a string
/// for [`post_and_pump`] to route.
pub(super) async fn pump(
    shared: &Arc<Shared>,
    msg: JsonRpcMessage,
    version: Option<String>,
    mirrors: ParamHeaders,
    slot: &mut Slot,
) -> Result<(), PumpFailure> {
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
        req = req.header(headers::PROTOCOL_VERSION, v);
    }
    // The draft's standard request headers mirror body fields for
    // intermediaries: `Mcp-Method` on every request POST, `Mcp-Name` for
    // `tools/call`/`resources/read`/`prompts/get` and the Tasks extension's
    // `tasks/*` (its task id, for routing). `2025-11-25` doesn't define them.
    let is_draft = version
        .as_deref()
        .is_some_and(|v| ProtocolVersion::from_wire(v) == ProtocolVersion::V2026_07_28);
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

    let mut attempts = 0;
    let resp = loop {
        let token = match &shared.bearer {
            Some(source) => source.bearer().await,
            None => None,
        };
        let mut attempt = req.try_clone().ok_or("HTTP request cannot be retried")?;
        if let Some(token) = &token {
            attempt = attempt.bearer_auth(token.as_str());
        }
        let sent_session = shared.session.lock().clone();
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
        if status.is_success() {
            break resp;
        }
        let www_authenticate = www_authenticate(resp.headers());
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = bounded_body(resp, &shared.limits).await;
        let rpc = body
            .as_ref()
            .ok()
            .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
            .and_then(|v| v.get("error").cloned())
            .and_then(|v| serde_json::from_value(v).ok());
        let mut message = format!("http status {status}");
        // "When a client receives HTTP 404 in response to a request containing
        // an `Mcp-Session-Id`, it MUST start a new session by sending a new
        // `InitializeRequest` without a session ID attached." Clearing the id
        // alone is not enough — the next POST would go out sessionless and be
        // refused as uninitialized — so the handshake this transport already
        // watched go past is replayed, and the original request retried once
        // against the session that establishes.
        // An answer to the server's request belongs to the session that
        // asked: the next one never asked it, and the same id there may be
        // another request. The recovery that sends it there is skipped.
        if status.as_u16() == 404
            && sent_session.is_some()
            && matches!(msg, JsonRpcMessage::Response(_))
        {
            tracing::debug!("an answer to a request from an expired session; dropped");
            return Ok(());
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
                .on_challenge(
                    status.as_u16(),
                    www_authenticate.as_deref(),
                    token.as_deref().map(String::as_str),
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
        if let JsonRpcMessage::Request(r) = &msg {
            shared.failures.lock().insert(
                r.id.clone(),
                TransportFailure::Http({
                    let mut failure = HttpFailure::new(status.as_u16(), message.clone());
                    failure.rpc = rpc;
                    failure.www_authenticate = www_authenticate;
                    failure.retry_after = retry_after;
                    failure
                }),
            );
        }
        return Err(message.into());
    };
    // Only successful responses can establish or replace a session.
    if let Some(sid) = resp
        .headers()
        .get(headers::SESSION_ID)
        .and_then(|v| v.to_str().ok())
    {
        *shared.session.lock() = Some(sid.to_string());
    }

    // The standalone stream belongs to the stateful transport, so open it as
    // soon as a negotiated stateful version proves we are on that path — see
    // [`listen`]. The earliest frame carrying one is the handshake's
    // `notifications/initialized`, so the stream is up before the client's
    // first request rather than waiting on one it may never make.
    // Either signal means this is a stateful connection: an outbound version
    // we have already negotiated, or the server minting a session id. The
    // second is what lets the *handshake itself* trigger this — a client has no
    // negotiated version yet when it POSTs `initialize`, so keying only on the
    // first opened the stream a POST too late.
    let stateful = version
        .as_deref()
        .map(ProtocolVersion::from_wire)
        .is_some_and(|v| v.is_stateful())
        || shared.session.lock().is_some();
    // The handshake's own stream opens once its answer is read, so that the
    // negotiated version is known and the stream's GET can carry it; any
    // other request opens it straight away.
    let is_initialize =
        matches!(&msg, JsonRpcMessage::Request(r) if r.method == request::INITIALIZE);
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
            stateful && is_initialize,
            slot,
        )
        .await?;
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
                Ok(())
            };
        }
        let frames = frames(&text, version.as_deref())?;
        let mut unanswered = matches!(msg, JsonRpcMessage::Request(_));
        slot.take();
        for mut frame in frames {
            let Some(answers) = post_member(&mut frame, &msg, !unanswered) else {
                continue;
            };
            if answers {
                unanswered = false;
                if let Ok(answer) = &frame {
                    learn_negotiated_version(shared, &msg, answer);
                    if stateful && is_initialize {
                        ensure_listening(shared).await;
                    }
                }
            }
            if !shared.deliver(frame, None).await {
                return Ok(());
            }
        }
        if unanswered {
            return Err(PumpFailure::Failed(
                "the server's JSON answer was not this request's response".into(),
            ));
        }
    }
    Ok(())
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

/// Record the version an `initialize` answer negotiated. It is the one frame
/// that states it outright, and it passes through here before the client sees
/// it; waiting for the client's `initialized` notification instead left the
/// version unknown until that notification's POST ran — so a `DELETE` right
/// after connecting, and the stream's first GET, went out without it.
pub(super) fn learn_negotiated_version(
    shared: &Shared,
    sent: &JsonRpcMessage,
    frame: &JsonRpcMessage,
) {
    if let (JsonRpcMessage::Request(q), JsonRpcMessage::Response(r)) = (sent, frame)
        && q.method == request::INITIALIZE
        && r.id.as_ref() == Some(&q.id)
        && let Some(version) = r
            .result
            .as_ref()
            .and_then(|result| result.get("protocolVersion"))
            .and_then(serde_json::Value::as_str)
    {
        *shared.version.lock() = Some(version.to_owned());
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
pub(super) async fn pump_sse(
    shared: &Arc<Shared>,
    mut response: reqwest::Response,
    request: &JsonRpcMessage,
    stateful: bool,
    version: Option<&str>,
    open_stream_on_answer: bool,
    slot: &mut Slot,
) -> Result<(), PumpFailure> {
    const MAX_RESUME_FAILURES: u32 = 8;
    let mut cursor = None;
    let mut retry = DEFAULT_SSE_RETRY;
    let mut resume_failures = 0u32;
    loop {
        let mut events = bounded_sse(response, shared.limits.max_response_bytes).eventsource();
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
                    let resumable = connection_dropped(&e);
                    let message = format!("sse stream error: {e}");
                    if !resumable {
                        return Err(message.into());
                    }
                    stream_err = Some(message);
                    break;
                }
            };
            if !event.id.is_empty() {
                cursor = Some(event.id);
            }
            if let Some(delay) = event.retry {
                retry = delay.max(MIN_SSE_RETRY);
            }
            if event.data.is_empty() || (!event.event.is_empty() && event.event != "message") {
                continue;
            }
            // A message got through: the stream works again. (The priming
            // event every resumed stream opens with, empty, proves nothing.)
            resume_failures = 0;
            let frames = frames(&event.data, version)?;
            let mut finished = false;
            for mut frame in frames {
                let Some(answers) = post_member(&mut frame, request, finished) else {
                    continue;
                };
                if answers {
                    finished = true;
                    if let Ok(answer) = &frame {
                        learn_negotiated_version(shared, request, answer);
                        if open_stream_on_answer {
                            ensure_listening(shared).await;
                        }
                    }
                    slot.take();
                }
                // SEP-2260: what arrives on a request's stream belongs to it.
                let related = match request {
                    JsonRpcMessage::Request(q) => Some(q.id.clone()),
                    _ => None,
                };
                if !shared.deliver(frame, related).await {
                    return Ok(());
                }
            }
            if finished {
                return Ok(());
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
                Ok(())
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
            let token = match &shared.bearer {
                Some(source) => source.bearer().await,
                None => None,
            };
            let mut get = shared
                .http
                .get(&shared.url)
                .header(ACCEPT, "text/event-stream")
                .header(headers::LAST_EVENT_ID, id);
            if let Some(sid) = shared.session.lock().clone() {
                get = get.header(headers::SESSION_ID, sid);
            }
            if let Some(version) = version {
                get = get.header(headers::PROTOCOL_VERSION, version);
            }
            if let Some(token) = &token {
                get = get.bearer_auth(token.as_str());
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
            if status.is_success() {
                break resp;
            }
            if status == reqwest::StatusCode::NOT_FOUND && stateful {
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
                && auth_attempts < 2
                && let Some(source) = &shared.bearer
            {
                let challenge = www_authenticate(resp.headers());
                if matches!(
                    source
                        .on_challenge(
                            status.as_u16(),
                            challenge.as_deref(),
                            token.as_deref().map(String::as_str),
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
///
/// Streamable HTTP gives a server two places to put a message it originates:
/// inline on the SSE stream of whichever POST it is currently answering, or
/// here. Which one it picks is the server's choice and nothing on the wire
/// announces it — the reference TypeScript SDK uses this stream, while
/// TurboMCP's own server answers inline. A client that never issues the `GET`
/// therefore looks completely correct against some servers and silently hangs
/// against others: every `elicitation/create`, `sampling/createMessage`, and
/// `roots/list` delivered here would simply never arrive, and the server would
/// wait out its own timeout.
///
/// Re-opening is not error recovery. The server is expected to end this stream
/// and have the client come back (SEP-1699), so a graceful close is a reconnect
/// signal; `Last-Event-ID` asks the server to resume from the last event it
/// managed to deliver, and its `retry:` field sets the delay when it has an
/// opinion.
///
/// Offering the stream is optional for a server. One that answers `405` (or
/// `404`/`501`) is saying it has nothing to push, which is a complete answer,
/// so the loop stops rather than reconnecting forever.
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
        if let Some(v) = shared.version.lock().clone() {
            req = req.header(headers::PROTOCOL_VERSION, v);
        }
        if let Some(id) = &last_event_id {
            req = req.header(headers::LAST_EVENT_ID, id);
        }

        // Kept, so a challenge can say which token it refused.
        let token = match &shared.bearer {
            Some(source) => source.bearer().await,
            None => None,
        };
        if let Some(token) = &token {
            req = req.bearer_auth(token.as_str());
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
        // [`connect_http`] is waiting on. Setting it repeatedly on reconnects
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
                // The backoff resets once the stream delivers something: one
                // that opens and ends at once is as good as a refusal.
                let mut delivered = false;
                let mut rotated = false;
                let mut events = bounded_sse(resp, shared.limits.max_response_bytes).eventsource();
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
                            if !connection_dropped(&e) {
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
                    if !event.id.is_empty() {
                        last_event_id = Some(event.id.clone());
                    }
                    if let Some(server_retry) = event.retry {
                        retry = server_retry.max(MIN_SSE_RETRY);
                    }
                    if event.data.is_empty()
                        || (!event.event.is_empty() && event.event != "message")
                    {
                        continue; // keep-alive / priming / non-message event
                    }
                    let decoded = frames(&event.data, shared.version.lock().as_deref());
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
                // 405/501 mean this server has no standalone stream, which is
                // permanent. 404 on a session-bearing GET means the *session*
                // is gone, which is recoverable and must not be mistaken for
                // the former — doing so silently killed the server→client
                // channel for the rest of the connection.
                if matches!(status.as_u16(), 405 | 501) {
                    tracing::debug!(%status, "server does not offer a standalone sse stream");
                    return;
                }
                // "When a client receives HTTP 404 in response to a request
                // containing an `MCP-Session-Id`, it MUST start a new session."
                // Through the same single-flight path the POSTs use: clearing
                // the id here instead left every later POST sessionless, so
                // each got a 400 rather than the 404 that triggers recovery,
                // and the client stayed broken for good.
                //
                // A 400 or 404 to a *resuming* GET may only mean the server no
                // longer has that stream (its event store expired it, or it
                // restarted; TurboMCP answers 400, others 404): the cursor is
                // dead, not necessarily the session.
                // Reopen without it before concluding anything; treating it as
                // a lost session re-initialized, kept the cursor, got 404
                // again, and looped with no delay until the server's session
                // table was full.
                if matches!(status.as_u16(), 400 | 404) && last_event_id.take().is_some() {
                    continue;
                }
                // A `401`/`403` is the bearer source's to answer (refresh,
                // re-authorize, step up), as it is for a POST: retrying with
                // the token just refused got the same answer forever.
                if matches!(status.as_u16(), 401 | 403)
                    && let Some(source) = &shared.bearer
                {
                    let challenge = www_authenticate(resp.headers());
                    match source
                        .on_challenge(
                            status.as_u16(),
                            challenge.as_deref(),
                            token.as_deref().map(String::as_str),
                        )
                        .await
                    {
                        Ok(true) if refusals == 0 => {
                            refusals = 1;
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
                        // Reopen at once on the new session, but only once in
                        // a row: a server that 404s every new session gets the
                        // backoff below, not a handshake per round trip.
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

        // Never sooner than the server asked (however long that is: the
        // stream used to stop for good past 30 s); longer the more it
        // refuses, up to `MAX_SSE_RETRY` or the server's own delay.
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
/// Remembers whatever it resolves.
pub(super) fn resolve_protocol_version(
    msg: &JsonRpcMessage,
    explicit: Option<ProtocolVersion>,
    shared: &Shared,
) -> Option<String> {
    // `initialize` *is* the negotiation: nothing has been agreed yet, so it
    // carries no version header and forgets any it inherited. After a failed
    // `server/discover` probe the remembered value was that probe's
    // `2026-07-28`, and the fallback `initialize` went out claiming it — a
    // strict legacy server refuses exactly that.
    if matches!(msg, JsonRpcMessage::Request(r) if r.method == request::INITIALIZE) {
        *shared.version.lock() = None;
        return None;
    }
    let version = explicit.map(|v| v.as_str().to_owned()).or_else(|| {
        match msg {
            JsonRpcMessage::Request(r) => r.params.as_ref(),
            JsonRpcMessage::Notification(n) => n.params.as_ref(),
            JsonRpcMessage::Response(_) => None,
        }?
        .get("_meta")?
        .get(turbomcp_core::meta::keys::PROTOCOL_VERSION)?
        .as_str()
        .map(str::to_owned)
    });

    let mut last = shared.version.lock();
    match version {
        Some(v) => {
            *last = Some(v.clone());
            Some(v)
        }
        None => last.clone(),
    }
}

/// Hold the handshake response until the standalone server→client stream has
/// been established (or the server has said it offers none).
///
/// Opening the stream is not the same as having opened it. It runs in a spawned
/// task, so without this the caller gets its client first and the stream races
/// to catch up. A server that pushes only on the standalone stream has nowhere
/// to deliver during that window, and the reference implementation does not
/// wait for us — it fails the request with `-32000 Connection closed`. Being a
/// race, it surfaces as an intermittent.
///
/// This lives in the transport rather than in [`connect_http`] because
/// attaching a bearer token means building the transport yourself and calling
/// [`ClientBuilder::connect`] directly, which is exactly the shape an
/// authenticated production client has — a check the common path skips is not
/// much of a check.
///
/// Bounded and never fatal. A server that will not answer the `GET` until the
/// handshake POST is fully drained would otherwise deadlock, and one that is
/// merely slow should not fail a connection that is otherwise fine — in both
/// cases the timeout leaves behaviour exactly as it was before this wait
/// existed.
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
