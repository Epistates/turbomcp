use super::*;

// ---- handlers ----------------------------------------------------------------

/// Read a single visible-ASCII `Mcp-Session-Id` header. Duplicate or non-ASCII
/// header values are rejected as `400 Bad Request` rather than silently picking
/// the first line.
pub(super) fn session_id_header(headers: &HeaderMap) -> Result<Option<&str>, Box<Response>> {
    let mut iter = headers.get_all(&headers::SESSION_ID).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(Box::new(session_header_rejection(
            "Mcp-Session-Id is given more than once",
        )));
    }
    let sid = first
        .to_str()
        .ok()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b)))
        .ok_or_else(|| {
            Box::new(session_header_rejection(
                "Mcp-Session-Id must contain only visible ASCII characters",
            ))
        })?;
    Ok(Some(sid))
}

pub(super) async fn mcp_post<S>(
    State(state): State<HttpState<S>>,
    Extension(admission): Extension<Admission>,
    peer: PeerIp,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Body,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    if let Some(rejection) = check_origin(&state.origins, &headers) {
        return rejection;
    }
    if let Some(rejection) = check_host(&state.hosts, &headers, &uri) {
        return rejection;
    }
    // Transports spec §Sending Messages to the Server: the client MUST list
    // both `application/json` and `text/event-stream` in `Accept` — a POST
    // may answer with either.
    if !guards::accepts_all(
        &headers,
        [&mime::APPLICATION_JSON, &mime::TEXT_EVENT_STREAM],
    ) {
        return not_acceptable_rejection(
            "POST requires an Accept header listing both application/json and text/event-stream",
        );
    }
    // The body is a JSON-RPC message, sent as `application/json`.
    if !is_json(&headers) {
        return unsupported_media_type_rejection();
    }

    // Resource-server auth (if configured) and identity/IP rate-limiting run
    // *before* reading the body off the socket: an unauthenticated or
    // over-budget caller must never allocate up to `max_body_bytes` or spend
    // JSON decode work.
    let authenticated = match enforce_auth(&state, &headers).await {
        Ok(authenticated) => authenticated,
        Err(rejection) => return *rejection,
    };
    let subject = authenticated.as_ref().and_then(|a| a.subject.clone());
    let expiry = authenticated.as_ref().and_then(|a| expires_at(&a.identity));
    let lapsed = authenticated
        .as_ref()
        .is_some_and(|a| token_lapsed(&a.identity));
    let client_ip = peer.client_ip(&state.trusted_proxies);
    if let Some(rejection) = enforce_rate_limit(&state, subject.as_deref(), client_ip).await {
        return rejection;
    }
    // The caller's share of the admission pool, held with the request's
    // slot: by a call that runs on after its client leaves too, so one
    // caller's abandoned calls can't fill the pool.
    let client = client_key(subject.as_deref(), client_ip);
    match streams::charge(&state.request_budget, client.clone(), "requests in flight") {
        Ok(share) => admission.charge(share),
        Err(rejection) => return *rejection,
    }

    // Over `max_body_bytes`, or cut off: answered as JSON-RPC (a `2026-07-28`
    // client reads a non-JSON `4xx` as a legacy server), keeping the status.
    let body = match axum::body::to_bytes(body, state.max_body_bytes).await {
        Ok(body) => body,
        Err(err) => return body_read_rejection(&err),
    };

    let mut msg = match turbomcp_core::codec::decode_message(&state.codec, &body) {
        Ok(msg) => msg,
        Err(bad) => return invalid_frame_response(&bad),
    };

    // What this endpoint knows about the request travels beside the message,
    // where the client can't write: the verified identity, the session, the
    // mirrors that arrived, and where session streams live.
    let mut ext = Extensions::new()
        .with(state.streams.clone())
        .with(peer.network(
            &state.trusted_proxies,
            NetworkFacts::http(peer.http_version()),
        ));
    #[cfg(unix)]
    if let Some(cred) = peer.unix_credentials() {
        ext.insert(cred);
    }
    if let Some(authenticated) = authenticated {
        ext.insert(authenticated.identity);
        if let Some(token) = authenticated.token {
            ext.insert(token);
        }
        // Where a handler says the call needs scopes this token lacks.
        ext.insert(ScopeChallenge::default());
        // What the authorization server's scopes imply, for every check.
        if let Some(rules) = state
            .authenticator
            .as_ref()
            .and_then(|authenticator| authenticator.scope_rules())
        {
            ext.insert(rules);
        }
    }

    // Reject duplicate singleton transport headers unconditionally across all
    // protocol wires and event-store settings (echoing the request id).
    if let Some(rejection) = reject_duplicate_singleton_headers(&headers, request_id(&msg).as_ref())
    {
        return rejection;
    }

    // "If the server receives a request with an invalid **or unsupported**
    // `MCP-Protocol-Version`, it MUST respond with `400 Bad Request`."
    //
    // Unsupported is measured against *this server's* set, which
    // `#[server(protocols(…))]` narrows — not against every version the crate
    // can parse. Tolerating a real-but-unserved version (`2024-11-05`, or
    // `2025-11-25` on a `2025-06-18`-only server) meant answering it in a wire
    // shape the client never asked for.
    let header_version = match version_header(&headers) {
        Ok(version) => version,
        Err(invalid) => {
            return version_header_rejection(
                request_id(&msg).as_ref(),
                invalid,
                &state.supported_versions,
            );
        }
    };
    if let Some(v) = header_version
        && !state.serves(v)
    {
        return version_header_rejection(request_id(&msg).as_ref(), v, &state.supported_versions);
    }
    // Header/body mirror validation (draft envelope): version header must
    // match a body-declared version; `Mcp-Method`/`Mcp-Name`/`Mcp-Param-*`
    // must mirror the body on draft requests. Runs BEFORE the dual-stack
    // routing below, which stamps a negotiated version into version-less
    // legacy bodies.
    if let Some(rejection) = validate_request_headers(&msg, &headers) {
        return rejection;
    }
    // A body stating a revision this server doesn't serve (with no header to
    // refuse first) is answered as that, not as a session-less request.
    let body_version = declared_version(&msg);
    if let Some(declared) = body_version
        && !state.serves(declared)
    {
        return version_header_rejection(
            request_id(&msg).as_ref(),
            declared,
            &state.supported_versions,
        );
    }
    // "The client MUST NOT send JSON-RPC responses" on `2026-07-28`, which
    // asks for input by returning results instead.
    if matches!(&msg, JsonRpcMessage::Response(_))
        && header_version
            .is_some_and(|v| ProtocolVersion::from_wire(v) == ProtocolVersion::V2026_07_28)
    {
        return response_on_stateless_wire_rejection();
    }
    // Whether this request rides the stateless wire. The body's own `_meta`
    // is the primary signal, but a request whose envelope is *missing* has no
    // body signal to read — the header is what still identifies the wire, and
    // rejecting such a request is the whole point (SEP-2575).
    let modern_wire = body_version
        .or(header_version)
        .is_some_and(|v| ProtocolVersion::from_wire(v) == ProtocolVersion::V2026_07_28);
    // `server/discover` exists only on 2026-07-28, so it rides that wire even
    // with no header or `_meta` to say so, and one missing its envelope is
    // malformed (400), not an error answered with 200. An endpoint that
    // doesn't serve 2026-07-28 still answers it as a method it doesn't have.
    let discover = msg.method() == Some("server/discover")
        && state.serves(ProtocolVersion::V2026_07_28.as_str());
    let stateless_request = (modern_wire || discover) && matches!(&msg, JsonRpcMessage::Request(_));

    // SEP-2575: a stateless request MUST carry `protocolVersion` and
    // `clientCapabilities` in `_meta`. The dispatcher rejects these too (every
    // transport must), but the status code is the transport's to set: these
    // are malformed requests, not application errors, so they are 400 rather
    // than the usual 200-with-an-error-body.
    if stateless_request
        && let JsonRpcMessage::Request(r) = &msg
        && let Some(field) = meta::missing_request_envelope_field(r.params.as_ref())
    {
        return envelope_rejection(&r.id, field);
    }

    // Hand the dispatcher the `Mcp-Param-*` mirrors that arrived, name
    // (lowercased) to raw value. It knows the tool's schema, so it is the one
    // that can tell which argument each mirrors and check the value; only we
    // know which headers were sent, and an *omitted* mirror is a validation
    // failure (SEP-2243 §Server Validation) the body alone cannot reveal. A
    // value that isn't visible ASCII is passed as `null`, which the dispatcher
    // refuses if the header is one the tool declares.
    if stateless_request {
        ext.insert(ObservedHeaders(
            headers
                .iter()
                .filter_map(|(name, value)| {
                    // `HeaderMap` stores header names lowercase already.
                    let param = name.as_str().strip_prefix(headers::MCP_PARAM_PREFIX)?;
                    let value = value.to_str().ok().map(str::to_owned);
                    Some((param.to_owned(), value))
                })
                .collect(),
        ));
    }

    // "An `Mcp-Session-Id` header on a request: ignore it" (2026-07-28, for a
    // stateless request). Honouring it sent a modern request carrying a stale
    // id (a dual-era client, a gateway replaying a sticky header) down the
    // session path to a bodiless 404, which the spec's own fallback algorithm
    // reads as "legacy HTTP+SSE server".
    let session_header = if modern_wire {
        None
    } else {
        match session_id_header(&headers) {
            Ok(sid) => sid.map(str::to_owned),
            Err(rejection) => return *rejection,
        }
    };

    // Dual-stack routing (module docs): legacy traffic carries its session;
    // modern stateless bodies pass through untouched.
    let is_initialize = msg.method() == Some("initialize");
    if state.serves_sessions()
        && state.authenticator.is_some()
        && state.session_terminator.is_none()
        && (is_initialize || session_header.is_some())
    {
        return sessions_need_an_owner();
    }
    let mut minted_session = None;
    if is_initialize {
        // A server that serves only `2026-07-28` has no session to give ("do
        // not mint or echo session IDs"): the dispatcher refuses the
        // handshake, naming the revisions it serves.
        if state.serves_sessions() {
            let sid = uuid::Uuid::new_v4().to_string();
            ext.insert(SessionId::new(sid.as_str()));
            minted_session = Some(sid);
        }
    } else if let Some(sid) = session_header {
        let session = SessionId::new(sid);
        // One call answers whether the caller owns the session and what it
        // negotiated, and hands the request what the server read for it.
        let stored = match &state.session_terminator {
            Some(terminator) => match terminator.admit(&session, subject.as_deref()).await {
                Ok(Some(view)) => {
                    state.sessions.touch(session.as_str(), subject.as_deref());
                    ext.extend(&view.extensions);
                    view.version
                }
                Ok(None) => return session_not_found(request_id(&msg).as_ref()),
                Err(e) => return protocol_error_response(&e, request_id(&msg)),
            },
            None => None,
        };
        if !message_has_version(&msg) {
            // What this session actually negotiated, in preference order:
            //
            // 1. The session's stored version. The spec has the server fall
            //    back to assuming a version only when it "has no other way to
            //    identify the version — for example, by relying on the
            //    protocol version negotiated during initialization", and a
            //    live session is precisely that other way. Reading the header
            //    first meant a client that sent something other than what it
            //    negotiated got answered in the shape it typed, not the one
            //    the two ends agreed on.
            // 2. `MCP-Protocol-Version`, which both revisions require on every
            //    post-`initialize` request, for a session this endpoint's
            //    backend cannot look up.
            // 3. `2025-11-25`, which keeps tolerant clients (rmcp, Codex)
            //    working when neither is available.
            let session_version = stored
                .or_else(|| header_version.map(ProtocolVersion::from_wire))
                .filter(ProtocolVersion::is_stateful)
                .unwrap_or(ProtocolVersion::V2025_11_25);
            meta::set_request_meta(
                &mut msg,
                meta::keys::PROTOCOL_VERSION,
                json!(session_version.as_str()),
            );
        }
        ext.insert(session);
    } else if !modern_wire && msg.method() != Some("server/discover") {
        // Neither a session nor the stateless envelope: the session path
        // requires a session (spec §Session Management), and 2026-07-28 "MUST
        // reject a request without the header". This used to be dispatched
        // and answered `200` with an in-band error, which a probe or a
        // gateway counts as a working call. `server/discover`, like
        // `initialize`, is how a client finds out which of the two it is
        // talking to, so it needs neither.
        //
        // An endpoint with no sessions to offer names what is actually
        // missing: the header 2026-07-28 requires, a header-validation
        // failure ("initialize a session" points a client at a handshake
        // this server refuses).
        if !state.serves_sessions() {
            return header_mismatch_rejection(
                request_id(&msg).as_ref(),
                "missing required MCP-Protocol-Version header",
            );
        }
        return session_required_rejection(request_id(&msg).as_ref());
    }

    // A modern `subscriptions/listen` request answers with a long-lived SSE
    // stream rather than a JSON body. (A legacy-stamped or malformed listen
    // comes back from the dispatcher as an error *response*, which the SSE
    // path renders as plain JSON — so the divert is safe on method alone.)
    let is_listen = msg.method() == Some("subscriptions/listen");
    let is_request = matches!(&msg, JsonRpcMessage::Request(_));
    // The priming event (an id and an empty `data`) is `2025-11-25`'s; a
    // strict `2025-06-18` client may try to parse the empty data as JSON.
    // Its events still carry ids, so it can still resume.
    let prime = declared_version(&msg)
        .or(header_version)
        .is_none_or(|v| ProtocolVersion::from_wire(v) != ProtocolVersion::V2025_06_18);
    let id = request_id(&msg);
    let request = McpRequest {
        message: msg,
        extensions: ext,
    };
    if is_listen {
        // A stream on a token past its `exp` would end the moment it began.
        if lapsed {
            return lapsed_token_rejection(state.authenticator.as_deref());
        }
        return listen_sse(&state, request, client, expiry, &admission).await;
    }

    // Every other *request* takes the lazy-upgrade path: plain JSON unless the
    // handler emits server→client messages mid-flight. `initialize` stays on
    // the inline path below — its response must carry the minted session
    // header, and the handshake never streams.
    if !is_initialize && is_request {
        return request_post(&state, request, stateless_request, prime, &admission).await;
    }

    let mut svc = state.service.clone();
    if let Err(e) = ready_catching_panics(&mut svc).await {
        return protocol_error_response(&e, id);
    }
    match call_catching_panics(&mut svc, id.clone(), request).await {
        Ok(Some(reply)) => {
            let mut resp = encode_json_response(&state.codec, &reply);
            // `initialize` reaches this inline path rather than `request_post`,
            // so it needs the same 404 upgrade: on the stateless wire the
            // method was removed, and the dispatcher answers `-32601`.
            apply_stateless_error_status(&mut resp, &reply, stateless_request);
            // A successful initialize hands the minted session back to the
            // client as the Mcp-Session-Id header.
            if let Some(sid) = minted_session
                && matches!(&reply, JsonRpcMessage::Response(r) if r.error.is_none())
                && let Ok(value) = HeaderValue::from_str(&sid)
            {
                state.sessions.register(&sid, subject.as_deref());
                resp.headers_mut().insert(headers::SESSION_ID, value);
            }
            resp
        }
        Ok(None) => StatusCode::ACCEPTED.into_response(), // notification: no body
        Err(e) => protocol_error_response(&e, id),
    }
}

/// The plain-JSON answer to a request: its reply, or the step-up `403` when
/// the handler said the call needs scopes the token lacks and the
/// authenticator can phrase the challenge. (A reply already streaming as SSE
/// has sent its `200` and stays as it is.)
pub(super) fn reply_response<S>(
    state: &HttpState<S>,
    reply: &JsonRpcMessage,
    challenge: Option<&ScopeChallenge>,
    stateless_request: bool,
) -> Response {
    if let (Some(scopes), Some(authenticator), JsonRpcMessage::Response(response)) = (
        challenge.and_then(ScopeChallenge::demanded),
        state.authenticator.as_deref(),
        reply,
    ) && let (Some(header), Some(id)) = (authenticator.insufficient_scope(scopes), &response.id)
    {
        return insufficient_scope(id, scopes, &header);
    }
    let mut resp = encode_json_response(&state.codec, reply);
    apply_stateless_error_status(&mut resp, reply, stateless_request);
    resp
}

/// Give a stateless-wire reply the HTTP status its JSON-RPC error code calls
/// for (transports spec / SEP-2575). Two codes are not "the request was fine,
/// the operation failed", so they do not get the usual `200`:
///
/// - `-32601` → `404`: on this wire the method does not exist, however well an
///   earlier revision defined it.
/// - `-32021` → `400`: the client did not declare a capability the call needs,
///   so the request was never valid to send.
/// - `-32020` → `400`: header/body validation failed. Most of these are caught
///   in [`validate_request_headers`] before dispatch, but a *missing*
///   `Mcp-Param-*` mirror is only detectable once the tool's schema is known,
///   so that one comes back from the dispatcher and is mapped here.
///
/// Everything else stays `200` with the error in the body — including
/// `-32602`, which a perfectly well-formed request earns by naming a missing
/// resource or a bad tool argument.
pub(super) fn apply_stateless_error_status(
    resp: &mut Response,
    reply: &JsonRpcMessage,
    enabled: bool,
) {
    let JsonRpcMessage::Response(r) = reply else {
        return;
    };
    let Some(code) = r.error.as_ref().map(|e| e.code) else {
        return;
    };
    // `UnsupportedProtocolVersionError`: "For HTTP, the response status code
    // MUST be `400 Bad Request`", whichever wire the body arrived on.
    if code == turbomcp_core::codes::UNSUPPORTED_PROTOCOL_VERSION {
        *resp.status_mut() = StatusCode::BAD_REQUEST;
        return;
    }
    if !enabled {
        return;
    }
    if code == turbomcp_core::codes::METHOD_NOT_FOUND {
        *resp.status_mut() = StatusCode::NOT_FOUND;
    } else if code == turbomcp_core::codes::MISSING_REQUIRED_CLIENT_CAPABILITY
        || code == turbomcp_core::codes::HEADER_MISMATCH
    {
        *resp.status_mut() = StatusCode::BAD_REQUEST;
    }
}

/// Open the SSE stream for a `subscriptions/listen` request: register a
/// per-stream writer (under a minted connection id) so the dispatcher's
/// subscription registry can reach this response, dispatch the listen, and —
/// if it was accepted — stream every pushed message as an SSE event.
///
/// The writer registration travels inside the stream state, so a client
/// disconnect (axum drops the body) unregisters it and ends the subscription
/// (transports spec §Cancellation: closing the stream is the cancellation
/// signal).
pub(super) async fn listen_sse<S>(
    state: &HttpState<S>,
    mut request: McpRequest,
    client: RateKey,
    expiry: Option<tokio::time::Instant>,
    admission: &Admission,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    // The slot is taken before the listen is dispatched, so a refused stream
    // never subscribes.
    let slot = match streams::admit(&state.stream_budget, client, "open streams") {
        Ok(slot) => slot,
        Err(rejection) => return *rejection,
    };
    let (mut outlet, rx) = Outlet::open("http-sse", &mut request);
    outlet._slot = Some(slot);
    // The subscription lasts as long as this stream: when the body is
    // dropped (the client hung up) or ends, its `ConnectionClosed` fires and
    // the server forgets the subscription and the watches it held.
    let closed = CancellationToken::new();
    request
        .extensions
        .insert(turbomcp_core::ConnectionClosed(closed.clone()));
    outlet._closed = Some(closed.drop_guard());

    let id = request_id(&request.message);
    let mut svc = state.service.clone();
    if let Err(e) = ready_catching_panics(&mut svc).await {
        return protocol_error_response(&e, id);
    }
    let has_session = request.extensions.contains::<SessionId>();
    match call_catching_panics(&mut svc, id.clone(), request).await {
        // Accepted: no JSON-RPC response; the ack notification is already in
        // the channel as the stream's first event.
        Ok(None) => {}
        // Rejected in-band (bad filter, legacy path, unsupported version),
        // with the status the stateless wire gives that error (a `-32021`
        // is `400`, not `200`), as any other request's.
        Ok(Some(reply)) => {
            let mut resp = encode_json_response(&state.codec, &reply);
            // Only upgrade `-32601` to HTTP 404 on the stateless `2026-07-28`
            // wire; a stateful `2025-11-25` client treats HTTP 404 with
            // `Mcp-Session-Id` as session expiry and resets its session.
            if !has_session {
                apply_stateless_error_status(&mut resp, &reply, true);
            }
            return resp;
        }
        Err(e) => return protocol_error_response(&e, id),
    }

    admission.release();
    // Enforce token expiry on long-lived `subscriptions/listen` streams just
    // like `GET` SSE and WebSocket connections. The server ends this
    // subscription on its own initiative, so it "SHOULD respond to the
    // original `subscriptions/listen` request with a completion result
    // before closing the stream", as at shutdown; the client then listens
    // again with a new token.
    let last = expiry.and(id).and_then(|id| {
        let result = serde_json::json!({
            "resultType": turbomcp_protocol::neutral::result_type::COMPLETE,
            "_meta": { turbomcp_core::meta::keys::SUBSCRIPTION_ID: id },
        });
        let msg = JsonRpcMessage::from(turbomcp_core::JsonRpcResponse::success(id, result));
        let json = state.codec.encode(&msg).ok()?;
        let mut event = Vec::with_capacity(json.len() + 8);
        event.extend_from_slice(b"data: ");
        event.extend_from_slice(&json);
        event.extend_from_slice(b"\n\n");
        Some(bytes::Bytes::from(event))
    });
    until_then(
        expiry,
        sse_response(
            state.codec,
            rx,
            outlet,
            state.sse_keepalive,
            state.shutdown.clone(),
        ),
        last,
    )
}

/// Dispatch one JSON-RPC request with a per-request server→client channel
/// (transports spec §Sending Messages: the server answers each POSTed request
/// with either a single JSON object or an SSE stream scoped to that request).
///
/// The request carries a [`Peer`] for its own channel under a minted
/// per-request connection id, so anything the handler emits mid-flight —
/// inline bidi requests on the legacy path, progress, log messages — reaches
/// this response. A request that answers within `sse_upgrade_after` and emits
/// nothing gets plain JSON. Otherwise the response becomes
/// `text/event-stream` at the first mid-flight message or when
/// `sse_upgrade_after` passes, whichever is first, carrying the
/// request-related messages followed by the final response, which terminates
/// the stream.
///
/// The call runs on a task of its own, which owns the channel and the
/// request's admission slot. What a client disconnect does to it depends on
/// the wire:
///
/// - `2026-07-28`: "the server MUST treat a client disconnect as cancellation
///   of that request", so the response holds an abort handle and dropping it
///   (axum drops the body) stops the call.
/// - `2025-06-18` / `2025-11-25`: "Disconnection SHOULD NOT be interpreted as
///   the client cancelling its request." A network blip or a proxy's idle cut
///   used to abort a side-effecting tool halfway; the call now runs to its
///   end, and is stopped by `notifications/cancelled`, by its session ending,
///   or by shutdown.
pub(super) async fn request_post<S>(
    state: &HttpState<S>,
    mut request: McpRequest,
    stateless_request: bool,
    prime: bool,
    admission: &Admission,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    let JsonRpcMessage::Request(req) = &request.message else {
        unreachable!("request_post is only called for requests");
    };
    let request_id = req.id.clone();
    let challenge = request.extensions.get::<ScopeChallenge>().cloned();
    let session = (!stateless_request)
        .then(|| request.extensions.get::<SessionId>())
        .flatten()
        .map(|s| s.as_str().to_owned());
    let detach = session.is_some();
    if let (Some(session), Some(store)) = (session.as_deref(), state.event_store.clone()) {
        return resumable_post(state, store, session.to_owned(), request, prime, admission).await;
    }
    // No event `id` on this stream, because this endpoint does not replay.
    //
    // Attaching one is a MAY, and it belongs entirely to §Resumability and
    // Redelivery: an id is what tells a client it may reconnect with
    // `Last-Event-ID` and be caught up. Nothing here reads that header — and
    // v4's own client sends it — so priming the stream turned a visible
    // disconnect into a silent gap the client believed it had recovered from.
    // A stream with no ids is plainly not resumable, which the spec allows and
    // a client can see.
    let (outlet, mut rx) = Outlet::open("http-post", &mut request);

    let mut svc = state.service.clone();
    if let Err(e) = ready_catching_panics(&mut svc).await {
        return protocol_error_response(&e, Some(request_id));
    }
    // The request slot goes with the call, so a call that outlives its
    // response still counts against `max_concurrent_requests`, and with the
    // request: a handler that runs on after the call was abandoned takes it
    // (see `Admission`). The call's task gives it back when it ends, if
    // nothing took it.
    request.extensions.insert(admission.clone());
    let session_guard = session.as_deref().map(|s| state.sessions.enter_call(s));
    let session_close = session_guard.as_ref().map(|g| g.close.clone());
    let session_tracker = session.as_deref().and_then(|s| state.sessions.tracker(s));
    // Charge a per-session tracker token onto the admission slot BEFORE
    // dispatch so a cooperatively-cancelled handler running inside
    // `VersionDispatcher`'s detached `within_grace` task keeps the session's
    // `TaskTracker` non-empty until cleanup actually finishes (so `DELETE`
    // awaits it bounded by `session_close_grace` before answering `204`).
    if let Some(tracker) = &session_tracker {
        admission.charge(tracker.token());
    }
    let call = call_catching_panics(&mut svc, Some(request_id.clone()), request);
    let slot = admission.release_on_drop();
    // The call's outcome travels apart from its mid-flight messages, so a
    // protocol error keeps its HTTP status (404 for an unknown session, 503
    // for a store outage). The channel closes exactly when the task ends (the
    // outlet holds its only strong sender), after the outcome is sent: drain
    // the channel, then read the outcome, and nothing is out of order.
    let (outcome_tx, outcome) = tokio::sync::oneshot::channel();
    let task_future = async move {
        let _slot = slot;
        let _session_guard = session_guard;
        let _ = outcome_tx.send(call.await);
        drop(outlet);
    };
    let task = match session_tracker {
        Some(tracker) => state.calls.spawn(tracker.track_future(task_future)),
        None => state.calls.spawn(task_future),
    };
    let abort = (!detach).then(|| AbortOnDrop(task.abort_handle()));

    let mut outcome = outcome;
    tokio::select! {
        biased;
        first = rx.recv() => match first {
            Some(first) => request_stream(
                state.codec,
                Some(first),
                rx,
                outcome,
                request_id,
                state.sse_keepalive,
                (abort, session_close),
            ),
            // The call ended without emitting anything first.
            None => match outcome.await {
                Ok(Ok(Some(reply))) => {
                    reply_response(state, &reply, challenge.as_ref(), stateless_request)
                }
                // Cancelled before it answered: nothing to say.
                Ok(Ok(None)) | Err(_) => empty_stream(),
                Ok(Err(e)) => protocol_error_response(&e, Some(request_id)),
            },
        },
        () = async {
            match session_close.as_ref() {
                Some(close) => close.cancelled().await,
                None => std::future::pending().await,
            }
        } => {
            // Session was terminated before headers flushed: answer 404 rather
            // than upgrading to 200 empty SSE.
            match outcome.try_recv() {
                Ok(Err(e)) => protocol_error_response(&e, Some(request_id)),
                _ => session_not_found(Some(&request_id)),
            }
        }
        // Still working: send the headers now and let keep-alives hold the
        // connection, rather than keep them back until the deadline (ours,
        // or a proxy's) cuts the call off.
        () = tokio::time::sleep(state.sse_upgrade_after) => request_stream(
            state.codec,
            None,
            rx,
            outcome,
            request_id,
            state.sse_keepalive,
            (abort, session_close),
        ),
    }
}

/// [`request_post`] on a session with an event store: the call's task numbers
/// and records each message (see [`resume`]) and the response is a primed,
/// resumable stream, unless the call answers first with nothing on the way,
/// in which case it is plain JSON as usual. The stream is published, and its
/// events reach the store, only once a response is about to carry its id: a
/// call answered with JSON gave no client anything to resume.
pub(super) async fn resumable_post<S>(
    state: &HttpState<S>,
    store: Arc<dyn resume::EventStore>,
    session: String,
    mut request: McpRequest,
    prime: bool,
    admission: &Admission,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    let JsonRpcMessage::Request(req) = &request.message else {
        unreachable!("request_post is only called for requests");
    };
    let request_id = req.id.clone();
    let challenge = request.extensions.get::<ScopeChallenge>().cloned();
    let (outlet, mut call_rx) = Outlet::open("http-post", &mut request);
    let mut svc = state.service.clone();
    if let Err(e) = ready_catching_panics(&mut svc).await {
        return protocol_error_response(&e, Some(request_id));
    }
    request.extensions.insert(admission.clone());
    let session_guard = state.sessions.enter_call(&session);
    let session_close = session_guard.close.clone();
    let session_tracker = state.sessions.tracker(&session);
    if let Some(tracker) = &session_tracker {
        admission.charge(tracker.token());
    }
    let call = call_catching_panics(&mut svc, Some(request_id.clone()), request);
    let slot = admission.release_on_drop();
    let (attached, mut events) = tokio::sync::mpsc::channel(SSE_CHANNEL_CAPACITY);
    let (recorder, publisher) = state.resumable.open_held(store, &session, attached);
    let stream = publisher.id().to_owned();
    let (outcome_tx, outcome) = tokio::sync::oneshot::channel();
    let id = request_id.clone();
    let task_future = async move {
        let _slot = slot;
        let _session_guard = session_guard;
        let run = async {
            let outcome = call.await;
            drop(outlet);
            outcome
        };
        let forward = async {
            while let Some(msg) = call_rx.recv().await {
                recorder.emit(msg).await;
            }
        };
        let (result, ()) = tokio::join!(run, forward);
        let last: Option<JsonRpcMessage> = match &result {
            Ok(reply) => reply.clone(),
            Err(e) => Some(
                turbomcp_core::JsonRpcResponse::error(
                    id,
                    super::reject::redacted_protocol_error(e),
                )
                .into(),
            ),
        };
        if let Some(last) = last {
            recorder.emit(last).await;
        }
        let _ = outcome_tx.send(result);
        recorder.finish().await;
    };
    match session_tracker {
        Some(tracker) => {
            state.calls.spawn(tracker.track_future(task_future));
        }
        None => {
            state.calls.spawn(task_future);
        }
    }

    let mut outcome = outcome;
    tokio::select! {
        biased;
        first = events.recv() => match first {
            None => match (&mut outcome).await {
                Ok(Ok(Some(reply))) => reply_response(state, &reply, challenge.as_ref(), false),
                Ok(Err(e)) => protocol_error_response(&e, Some(request_id)),
                Ok(Ok(None)) | Err(_) => empty_stream(),
            },
            // Answered with nothing on the way: plain JSON, with the status
            // the outcome calls for.
            Some((_, JsonRpcMessage::Response(_))) => match (&mut outcome).await {
                Ok(Ok(Some(reply))) => reply_response(state, &reply, challenge.as_ref(), false),
                Ok(Err(e)) => protocol_error_response(&e, Some(request_id)),
                Ok(Ok(None)) | Err(_) => empty_stream(),
            },
            Some(first) => {
                publisher.publish().await;
                resume::resumable_stream(
                    state.codec,
                    stream,
                    prime,
                    vec![first],
                    Some(events),
                    (state.sse_keepalive, state.sse_polling.filter(|_| prime)),
                    (None, Some(session_close)),
                )
            }
        },
        // The call ended and nothing reached the stream: it was cancelled
        // (a reply is emitted before the outcome, so `events` has it).
        // Waiting out the upgrade would hold the POST for nothing.
        ended = &mut outcome => match ended {
            Ok(Ok(Some(reply))) => reply_response(state, &reply, challenge.as_ref(), false),
            Ok(Err(e)) => protocol_error_response(&e, Some(request_id)),
            Ok(Ok(None)) | Err(_) => empty_stream(),
        },
        () = session_close.cancelled() => {
            // Session was terminated before headers flushed: answer 404 rather
            // than upgrading to 200 SSE.
            match outcome.try_recv() {
                Ok(Err(e)) => protocol_error_response(&e, Some(request_id)),
                _ => session_not_found(Some(&request_id)),
            }
        }
        () = tokio::time::sleep(state.sse_upgrade_after) => {
            publisher.publish().await;
            resume::resumable_stream(
                state.codec,
                stream,
                prime,
                Vec::new(),
                Some(events),
                (state.sse_keepalive, state.sse_polling.filter(|_| prime)),
                (None, Some(session_close)),
            )
        }
    }
}

/// `GET` with `Last-Event-ID` on a session with an event store: replay the
/// named stream after that event, then follow it live while its call (or,
/// for the session's `GET` stream, the stream itself) runs. `slot` is the
/// connection's place in the stream budget. Polling cuts the connection only
/// when `pollable`: a `2025-06-18` stream runs to its response.
pub(super) async fn resume_stream<S>(
    state: &HttpState<S>,
    session: &str,
    last_event_id: &str,
    pollable: bool,
    slot: StreamSlot,
) -> Response {
    let Some(store) = state.event_store.as_deref() else {
        unreachable!("only called with an event store");
    };
    let Some((stream, after)) = resume::parse_event_id(last_event_id) else {
        return unknown_event_rejection(last_event_id);
    };
    match state.resumable.resume(store, session, stream, after).await {
        Ok(Some((events, live))) => resume::resumable_stream(
            state.codec,
            stream.to_owned(),
            false,
            events.into_iter().map(|e| (e.seq, e.message)).collect(),
            live,
            (state.sse_keepalive, state.sse_polling.filter(|_| pollable)),
            (Some(Box::new(slot)), state.sessions.close_token(session)),
        ),
        Ok(None) => unknown_event_rejection(last_event_id),
        Err(e) => protocol_error_response(&ProtocolError::Unavailable(e.to_string()), None),
    }
}

/// The legacy (`2025-11-25`) server→client SSE stream: `GET` with an
/// `Mcp-Session-Id` opens the session's notification stream (transports spec
/// §Listening for Messages). The stream is registered as the session's in this
/// endpoint's [`SessionStreams`]; a newer GET stream replaces an older one (the
/// spec forbids broadcasting one message across streams). With an event
/// store the stream is resumable (see [`resumable_get`]).
///
/// A 2026-07-28-only endpoint never GETs — it subscribes via
/// `subscriptions/listen` over POST — so GET answers `405` before Accept/session
/// checks. A stateful/dual-stack endpoint requires `Mcp-Session-Id` on GET and
/// answers `400` when it is absent.
pub(super) async fn mcp_get<S>(
    State(state): State<HttpState<S>>,
    Extension(admission): Extension<Admission>,
    peer: PeerIp,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    if let Some(rejection) = check_origin(&state.origins, &headers) {
        return rejection;
    }
    if let Some(rejection) = check_host(&state.hosts, &headers, &uri) {
        return rejection;
    }
    // A server that supports only 2026-07-28 "SHOULD respond as follows:
    // HTTP GET or DELETE to the MCP endpoint: respond with `405 Method Not
    // Allowed`."
    if !state.serves_sessions() {
        return method_not_allowed("this endpoint serves only 2026-07-28, which has no GET stream");
    }
    // Transports spec §Listening for Messages from the Server: the client
    // MUST list `text/event-stream` in `Accept`.
    if !accepts(&headers, &mime::TEXT_EVENT_STREAM) {
        return not_acceptable_rejection("GET requires an Accept header listing text/event-stream");
    }
    if let Some(rejection) = reject_duplicate_singleton_headers(&headers, None) {
        return rejection;
    }
    if let Some(rejection) = state.reject_version_header(&headers) {
        return rejection;
    }
    // The GET stream is part of the protected resource; require auth too.
    let (subject, expiry) = match enforce_auth(&state, &headers).await {
        // A stream on a token past its `exp` would end the moment it began.
        Ok(Some(authenticated)) if token_lapsed(&authenticated.identity) => {
            return lapsed_token_rejection(state.authenticator.as_deref());
        }
        Ok(authenticated) => (
            authenticated.as_ref().and_then(|a| a.subject.clone()),
            authenticated.as_ref().and_then(|a| expires_at(&a.identity)),
        ),
        Err(rejection) => return *rejection,
    };
    let client_ip = peer.client_ip(&state.trusted_proxies);
    if let Some(rejection) = enforce_rate_limit(&state, subject.as_deref(), client_ip).await {
        return rejection;
    }
    let sid = match session_id_header(&headers) {
        Ok(Some(sid)) => sid,
        Ok(None) => return session_required_rejection(None),
        Err(rejection) => return *rejection,
    };

    if state.authenticator.is_some() && state.session_terminator.is_none() {
        return sessions_need_an_owner();
    }
    let stored = match &state.session_terminator {
        Some(terminator) => match terminator
            .admit(&SessionId::new(sid), subject.as_deref())
            .await
        {
            Ok(Some(view)) => {
                state.sessions.touch(sid, subject.as_deref());
                view.version
            }
            Ok(None) => return session_not_found(None),
            Err(e) => return protocol_error_response(&e, None),
        },
        None => None,
    };
    // A `2025-06-18` stream is neither primed (its client may parse the
    // empty `data` as JSON) nor cut for polling (that revision's streams run
    // to their responses), by what the session negotiated, or failing that,
    // what the header says.
    let session_version = stored.or_else(|| {
        version_header(&headers)
            .ok()
            .flatten()
            .map(ProtocolVersion::from_wire)
    });
    let unprimed = session_version == Some(ProtocolVersion::V2025_06_18);
    let client = client_key(subject.as_deref(), client_ip);
    let slot = match streams::admit(&state.stream_budget, client.clone(), "open streams") {
        Ok(slot) => slot,
        Err(rejection) => return *rejection,
    };
    // "Resumption is always via HTTP GET with `Last-Event-ID`." Without an
    // event store nothing carries an id, so the header can't name anything
    // and the request is the session's standalone stream as usual.
    // A token that has expired authorizes nothing more: the stream ends at
    // its `exp`, as a WebSocket connection does, and the client reconnects
    // (resuming, with an event store) on a fresh one.
    if let Some(store) = state.event_store.clone() {
        let mut last_events = headers.get_all(&headers::LAST_EVENT_ID).iter();
        let last_event = match last_events.next() {
            Some(first) => {
                if last_events.next().is_some() {
                    return unknown_event_rejection("<repeated>");
                }
                match first.to_str() {
                    Ok(s) => Some(s),
                    Err(_) => return unknown_event_rejection("<non-ascii>"),
                }
            }
            None => None,
        };
        admission.release();
        let prime = !unprimed;
        return until(
            expiry,
            match last_event {
                Some(last) => resume_stream(&state, sid, last, prime, slot).await,
                None => {
                    resumable_get(&state, store, sid, subject.as_deref(), prime, slot, client).await
                }
            },
        );
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<JsonRpcMessage>(SSE_CHANNEL_CAPACITY);
    // One stream per session: a newer GET replaces this one in the registry
    // the dispatcher publishes through, and ends it.
    let peer = Peer::new(format!("http-get-{}", uuid::Uuid::new_v4()), &tx);
    // Ended by a newer `GET`, by the session ending (`DELETE` here, or the
    // dispatcher's idle sweep, through `SessionStreams::close`), or at
    // shutdown.
    let close = state.shutdown.child_token();
    let guard = match register_get_stream(&state, sid, subject.as_deref(), peer, &close).await {
        Ok(guard) => guard,
        Err(rejection) => return *rejection,
    };
    let outlet = Outlet {
        _tx: tx,
        _guard: Some(guard),
        _slot: Some(slot),
        _closed: None,
    };
    admission.release();
    until(
        expiry,
        sse_response(state.codec, rx, outlet, state.sse_keepalive, close),
    )
}

/// Make `peer` the session's `GET` stream, ended by `close`, once the session
/// is known to still exist.
///
/// The ownership check ran before this, and a `DELETE` landing between the
/// two closed the session's streams before this one was registered, so
/// nothing would ever have closed it. Asking again after registering covers
/// every order: a `DELETE` that removed the session first fails this check,
/// and one that comes after it finds the registration to close.
async fn register_get_stream<S>(
    state: &HttpState<S>,
    session: &str,
    owner: Option<&str>,
    peer: Peer,
    close: &CancellationToken,
) -> Result<StreamGuard, Box<Response>> {
    let guard = state.streams.register(session, peer, close.clone());
    if let Some(terminator) = &state.session_terminator {
        match terminator.owns(&SessionId::new(session), owner).await {
            Ok(true) => {}
            Ok(false) => return Err(Box::new(session_not_found(None))),
            Err(e) => return Err(Box::new(protocol_error_response(&e, None))),
        }
    }
    Ok(guard)
}

/// `response` with its body ended at `deadline`, if there is one.
pub(super) fn until(deadline: Option<tokio::time::Instant>, response: Response) -> Response {
    until_then(deadline, response, None)
}

/// `response` with its body ended at `deadline`, if there is one, and `last`
/// written after it when the deadline is what ended it.
pub(super) fn until_then(
    deadline: Option<tokio::time::Instant>,
    response: Response,
    last: Option<bytes::Bytes>,
) -> Response {
    let Some(deadline) = deadline else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cutting = Arc::clone(&cut);
    let body = futures::StreamExt::take_until(body.into_data_stream(), async move {
        tokio::time::sleep_until(deadline).await;
        cutting.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let tail = futures::StreamExt::filter_map(
        futures::stream::once(async move {
            last.filter(|_| cut.load(std::sync::atomic::Ordering::SeqCst))
        }),
        |last| futures::future::ready(last.map(Ok::<_, axum::Error>)),
    );
    Response::from_parts(
        parts,
        axum::body::Body::from_stream(futures::StreamExt::chain(body, tail)),
    )
}

/// The session's `GET` stream, made resumable by the event store: every
/// message is numbered and recorded, and the stream outlives its connection.
/// A client that loses the connection (or is asked to poll) sends `GET` with
/// `Last-Event-ID` and gets what it missed, messages sent while no
/// connection carried the stream included. The stream ends when a fresh `GET`
/// replaces it, the session ends, the server shuts down, or no connection has
/// carried it for `detached_stream_ttl`.
///
/// While no connection carries it, the stream holds a place in the detached
/// budget, charged to `client`, who opened it. A stream that loses its
/// connection when there is no place for it ends at once, as at its TTL:
/// one caller hanging up on stream after stream can wait out only its own
/// share, not the endpoint's.
pub(super) async fn resumable_get<S>(
    state: &HttpState<S>,
    store: Arc<dyn resume::EventStore>,
    session: &str,
    owner: Option<&str>,
    prime: bool,
    slot: StreamSlot,
    client: RateKey,
) -> Response {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<JsonRpcMessage>(SSE_CHANNEL_CAPACITY);
    let peer = Peer::new(format!("http-get-{}", uuid::Uuid::new_v4()), &tx);
    let close = state.shutdown.child_token();
    let guard = match register_get_stream(state, session, owner, peer, &close).await {
        Ok(guard) => guard,
        Err(rejection) => return *rejection,
    };
    let (attached, events) = tokio::sync::mpsc::channel(SSE_CHANNEL_CAPACITY);
    let recorder = state.resumable.open(store, session, attached);
    let stream = recorder.id().to_owned();
    let ttl = state.detached_stream_ttl;
    let detached_budget = state.detached_budget.clone();
    let stream_close = close.clone();
    state.calls.spawn(async move {
        // The registry entry and the queue's only sender: while this task
        // runs, the dispatcher reaches the stream, connection or not.
        let (_tx, _guard) = (tx, guard);
        let check = (ttl / 4).clamp(Duration::from_millis(50), Duration::from_secs(5));
        let mut tick = tokio::time::interval(check);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Since when no connection has carried the stream, and its place in
        // the detached budget meanwhile.
        let mut detached: Option<(tokio::time::Instant, StreamSlot)> = None;
        loop {
            tokio::select! {
                () = close.cancelled() => break,
                msg = rx.recv() => match msg {
                    Some(msg) => recorder.emit(msg).await,
                    None => break,
                },
                _ = tick.tick() => {
                    if recorder.attached().await {
                        detached = None;
                    } else if let Some((since, _)) = &detached {
                        if since.elapsed() >= ttl {
                            break;
                        }
                    } else {
                        match streams::admit(&detached_budget, client.clone(), "detached streams") {
                            Ok(place) => detached = Some((tokio::time::Instant::now(), place)),
                            // No room to wait for a resume.
                            Err(_) => break,
                        }
                    }
                }
            }
        }
        recorder.finish().await;
    });
    resume::resumable_stream(
        state.codec,
        stream,
        prime,
        Vec::new(),
        Some(events),
        (state.sse_keepalive, state.sse_polling.filter(|_| prime)),
        (Some(Box::new(slot)), Some(stream_close)),
    )
}

/// Client-initiated session termination (`2025-11-25` spec §Session
/// Management). With a [`SessionTerminator`] configured
/// ([`HttpConfig::with_session_terminator`]): a `DELETE` carrying an
/// `Mcp-Session-Id` ends that session — `204` if it existed, `404` if not.
/// Without one, the spec permits refusing: `405`. The endpoint is part of the
/// protected resource, so the origin + auth guards apply.
pub(super) async fn mcp_delete<S>(
    State(state): State<HttpState<S>>,
    peer: PeerIp,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    if let Some(rejection) = check_origin(&state.origins, &headers) {
        return rejection;
    }
    if let Some(rejection) = check_host(&state.hosts, &headers, &uri) {
        return rejection;
    }
    if !state.serves_sessions() {
        return method_not_allowed("this endpoint serves only 2026-07-28, which has no sessions");
    }
    if let Some(rejection) = reject_duplicate_singleton_headers(&headers, None) {
        return rejection;
    }
    if let Some(rejection) = state.reject_version_header(&headers) {
        return rejection;
    }
    let subject = match enforce_auth(&state, &headers).await {
        Ok(authenticated) => authenticated.and_then(|a| a.subject),
        Err(rejection) => return *rejection,
    };
    // Rate-limit termination like POST/GET — otherwise it's an unthrottled
    // endpoint even though it mutates session state.
    if let Some(rejection) = enforce_rate_limit(
        &state,
        subject.as_deref(),
        peer.client_ip(&state.trusted_proxies),
    )
    .await
    {
        return rejection;
    }
    let Some(terminator) = &state.session_terminator else {
        return method_not_allowed_with_allow(
            "client-initiated session termination is not supported; sessions expire by eviction",
            "GET, POST",
        );
    };
    let sid = match session_id_header(&headers) {
        Ok(Some(sid)) => sid,
        Ok(None) => return session_required_rejection(None),
        Err(rejection) => return *rejection,
    };
    match terminator
        .terminate(&SessionId::new(sid), subject.as_deref())
        .await
    {
        Ok(true) => {
            let tracker = state.sessions.terminate(sid);
            state.streams.close(sid);
            state
                .resumable
                .terminate_session(sid, state.event_store.as_deref())
                .await;
            if let Some(tasks) = tracker {
                tasks.close();
                if tokio::time::timeout(state.session_close_grace, tasks.wait())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        session = sid,
                        running = tasks.len(),
                        grace = ?state.session_close_grace,
                        "in-flight session handlers did not finish within session_close_grace"
                    );
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        // Unknown/already-terminated session: the spec maps this to 404 so the
        // client knows it's gone.
        Ok(false) => session_not_found(None),
        Err(e) => protocol_error_response(&e, None),
    }
}

/// The health check ([`HttpConfig::with_health_check`]): `200` while serving,
/// `503` once shutdown has begun.
pub(super) async fn health<S>(State(state): State<HttpState<S>>) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    if state.shutdown.is_cancelled() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "draining" })),
        )
            .into_response()
    } else {
        Json(json!({ "status": "ok" })).into_response()
    }
}

/// Serve the RFC 9728 Protected Resource Metadata document (public, no auth).
/// Only routed when an authenticator is configured.
pub(super) async fn resource_metadata<S>(
    State(state): State<HttpState<S>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response
where
    S: McpService + Clone + Sync,
    S::Future: Send + 'static,
{
    if let Some(rejection) = check_host(&state.hosts, &headers, &uri) {
        return rejection;
    }
    match &state.authenticator {
        Some(authenticator) => Json(authenticator.resource_metadata()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub(super) fn encode_json_response(codec: &DefaultCodec, msg: &JsonRpcMessage) -> Response {
    match codec.encode(msg) {
        Ok(bytes) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            bytes,
        )
            .into_response(),
        Err(e) => {
            let id = match msg {
                JsonRpcMessage::Response(r) => r.id.clone(),
                _ => None,
            };
            protocol_error_response(&ProtocolError::from(e), id)
        }
    }
}
