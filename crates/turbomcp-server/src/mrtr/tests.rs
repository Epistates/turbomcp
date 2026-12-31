#[derive(serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)] // only its schema is used
struct Flat {
    /// Your name.
    name: String,
    age: Option<u8>,
    agree: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[allow(dead_code)] // only its schema is used
struct Nested {
    address: Flat,
}

#[test]
fn a_form_schema_is_flat_and_a_nested_type_is_refused() {
    let flat = neutral::ElicitParams::new("q", crate::mrtr::form_schema::<Flat>());
    assert!(flat.validate().is_ok(), "{:?}", flat.requested_schema);
    assert_eq!(
        flat.requested_schema["properties"]["age"]["type"],
        "integer"
    );
    assert_eq!(
        flat.requested_schema["properties"]["name"]["description"],
        "Your name."
    );
    let nested = neutral::ElicitParams::new("q", crate::mrtr::form_schema::<Nested>());
    let refused = nested.validate().unwrap_err();
    assert!(refused.to_string().contains("address"), "{refused}");
}

use super::handle::{elicit_url_request_value, parse_elicit_outcome};
use super::*;
use serde_json::Map;
use turbomcp_core::McpErrorKind;

/// A minimal schema inside the form subset, for the tests that care about
/// delivery rather than what is being asked.
fn form_schema() -> Value {
    json!({ "type": "object", "properties": { "answer": { "type": "string" } } })
}

#[test]
fn sign_verify_roundtrip_binds_method_and_rejects_tampering() {
    let sealer = StateSealer::new();
    let token = sealer
        .seal("tools/call", None, &json!({"step": 2}))
        .unwrap();
    assert_eq!(
        sealer.open("tools/call", None, &token).unwrap(),
        json!({"step": 2})
    );
    // Bound to the originating method.
    assert!(sealer.open("prompts/get", None, &token).is_err());
    // A flipped byte fails authentication.
    let mut tampered = token.clone().into_bytes();
    let mid = tampered.len() / 2;
    tampered[mid] = if tampered[mid] == b'A' { b'B' } else { b'A' };
    assert!(
        sealer
            .open("tools/call", None, &String::from_utf8(tampered).unwrap())
            .is_err()
    );
    // A different server's sealer rejects it too.
    assert!(StateSealer::new().open("tools/call", None, &token).is_err());
}

/// The client can't read what a handler stored, nor the principal it is
/// bound to: the state is sealed, not just signed.
#[test]
fn a_sealed_state_reveals_nothing_to_the_client() {
    let sealer = StateSealer::new();
    let token = sealer
        .seal(
            "tools/call",
            Some("alice@example.com"),
            &json!({ "secret": "the-handler-kept-this" }),
        )
        .unwrap();
    let bytes = URL_SAFE_NO_PAD
        .decode(token.strip_prefix("v2.").unwrap())
        .unwrap();
    let shown = String::from_utf8_lossy(&bytes);
    assert!(!shown.contains("the-handler-kept-this"), "{shown}");
    assert!(!shown.contains("alice"), "{shown}");
    // Two seals of the same state differ (a fresh nonce each time).
    let again = sealer
        .seal(
            "tools/call",
            Some("alice@example.com"),
            &json!({ "secret": "the-handler-kept-this" }),
        )
        .unwrap();
    assert_ne!(token, again);
}

/// Rotation: a key moved to `previous` still opens the states it sealed,
/// new states are sealed with the current key, and a key that was dropped
/// opens nothing.
#[test]
fn rotated_keys_keep_states_in_flight_working() {
    let old = [1u8; 32];
    let new = [2u8; 32];
    let before = StateSealer::from_keys(old, []);
    let in_flight = before.seal("tools/call", None, &json!(1)).unwrap();

    let during = StateSealer::from_keys(new, [old]);
    assert_eq!(
        during.open("tools/call", None, &in_flight).unwrap(),
        json!(1)
    );
    let fresh = during.seal("tools/call", None, &json!(2)).unwrap();
    assert!(
        before.open("tools/call", None, &fresh).is_err(),
        "sealed with the new key"
    );

    let after = StateSealer::from_keys(new, []);
    assert!(after.open("tools/call", None, &in_flight).is_err());
    assert_eq!(after.open("tools/call", None, &fresh).unwrap(), json!(2));
}

/// The point of `ServerBuilder::with_state_key`: replicas that share a key
/// redeem each other's states, so an elicitation survives being re-issued
/// to a different instance (or to the same one after a restart). Without
/// it every replica mints its own secret and MRTR breaks behind a load
/// balancer.
#[test]
fn a_shared_key_lets_another_replica_redeem_the_state() {
    let key = [7u8; 32];
    let replica_a = StateSealer::from_keys(key, []);
    let replica_b = StateSealer::from_keys(key, []);

    let token = replica_a
        .seal("tools/call", Some("user-1"), &json!({"step": 2}))
        .unwrap();
    assert_eq!(
        replica_b
            .open("tools/call", Some("user-1"), &token)
            .unwrap(),
        json!({"step": 2}),
        "a replica sharing the key must redeem the state"
    );

    // Sharing the key does not weaken the other bindings: a different
    // principal still cannot replay another's state.
    assert!(
        replica_b
            .open("tools/call", Some("user-2"), &token)
            .is_err()
    );
    // And a replica on a *different* key (mid-rotation) rejects it.
    assert!(
        StateSealer::from_keys([8u8; 32], [])
            .open("tools/call", Some("user-1"), &token)
            .is_err()
    );
}

#[test]
fn state_is_bound_to_the_minting_principal() {
    let sealer = StateSealer::new();
    let token = sealer
        .seal("tools/call", Some("alice"), &json!({"step": 1}))
        .unwrap();
    // Same principal redeems it.
    assert!(sealer.open("tools/call", Some("alice"), &token).is_ok());
    // A different principal — even authenticated — cannot.
    assert!(sealer.open("tools/call", Some("mallory"), &token).is_err());
    // Nor can an unauthenticated retry of an authenticated state.
    assert!(sealer.open("tools/call", None, &token).is_err());
}

#[test]
fn oversized_state_is_the_servers_error_and_names_the_knob() {
    let sealer = StateSealer::new();
    let big = json!({ "blob": "x".repeat(DEFAULT_STATE_BYTES) });
    let err = sealer.seal("tools/call", None, &big).unwrap_err();
    assert!(matches!(err.kind(), McpErrorKind::Internal), "{err:?}");
    assert!(err.to_string().contains("request_state_limit"), "{err}");
    // And a larger configured limit admits it.
    let roomy = StateSealer::new().with_limit(2 * DEFAULT_STATE_BYTES);
    assert!(roomy.seal("tools/call", None, &big).is_ok());
}

/// An undeclared capability is `MissingRequiredCapability` (`-32021`), not
/// invalid params: SEP-2575 requires the refusal to name what the client
/// must declare so it can re-declare and retry, and a `-32602` carries no
/// such affordance.
#[tokio::test]
async fn elicit_without_declared_capability_is_an_error_not_an_abort() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({}))),
        BTreeMap::new(),
        None,
        false,
    );
    let err = handle
        .elicit("k", neutral::ElicitParams::new("?", form_schema()))
        .await
        .expect_err("must not send undeclared input requests");
    assert!(
        matches!(err.kind(), McpErrorKind::MissingRequiredCapability(c) if c == "elicitation"),
        "got {err:?}"
    );
    assert!(handle.collected().is_empty(), "nothing may be recorded");
}

#[tokio::test]
async fn elicit_url_records_url_mode_request() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        // URL mode is declared explicitly; bare `elicitation` is form.
        Some(Arc::new(json!({ "elicitation": { "url": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    let err = handle
        .elicit_url(
            "k",
            neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go")
                .with_elicitation_id("eid-1"),
        )
        .await
        .expect_err("no cached response → abort");
    assert!(err.is_input_required());
    let collected = handle.collected();
    let params = &collected["k"]["params"];
    assert_eq!(params["mode"], "url");
    assert_eq!(params["url"], "https://auth.example/go");
    // The frozen `2026-07-28` has no `elicitationId`. Even a handler that
    // sets one explicitly must not put it on this wire — the field was
    // deleted at freeze along with `notifications/elicitation/complete`.
    assert!(
        params.get("elicitationId").is_none(),
        "the draft wire defines no elicitationId"
    );
}

/// The legacy counterpart: `2025-11-25` *requires* `elicitationId` on a
/// URL-mode request, and the handler's explicit id is carried verbatim.
#[tokio::test]
async fn elicit_url_carries_elicitation_id_on_legacy() {
    let (handle, pending, mut rx, _guard) = bidi_handle("bidi-elicit-url");
    let task = tokio::spawn(async move {
        handle
            .elicit_url(
                "k",
                neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go")
                    .with_elicitation_id("eid-1"),
            )
            .await
    });

    let req = next_request(&mut rx).await;
    let params = req.params.clone().expect("params");
    assert_eq!(params["mode"], "url");
    assert_eq!(params["elicitationId"], "eid-1");
    pending.complete_unscoped(JsonRpcResponse::success(
        req.id,
        json!({ "action": "accept" }),
    ));
    task.await.unwrap().expect("the client accepted");
}

#[test]
fn elicit_url_wire_value_carries_elicitation_id_only_when_given() {
    let params = neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go");
    let legacy = elicit_url_request_value(&params, Some("eid-9".to_string()));
    assert_eq!(legacy["params"]["elicitationId"], "eid-9");
    let draft = elicit_url_request_value(&params, None);
    assert!(draft["params"].get("elicitationId").is_none());
    // The fields both wires share survive either way.
    assert_eq!(draft["params"]["mode"], "url");
    assert_eq!(draft["params"]["url"], "https://auth.example/go");
}

/// Minting only happens on the wire that has somewhere to put the id.
#[tokio::test]
async fn elicit_url_mints_an_id_when_unset_on_legacy() {
    let (handle, pending, mut rx, _guard) = bidi_handle("bidi-elicit-mint");
    let task = tokio::spawn(async move {
        handle
            .elicit_url(
                "k",
                neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go"),
            )
            .await
    });

    let req = next_request(&mut rx).await;
    let params = req.params.clone().expect("params");
    let id = params["elicitationId"]
        .as_str()
        .expect("a minted elicitationId");
    assert!(!id.is_empty());
    pending.complete_unscoped(JsonRpcResponse::success(
        req.id,
        json!({ "action": "accept" }),
    ));
    task.await.unwrap().expect("the client accepted");
}

#[tokio::test]
async fn elicitation_complete_reaches_only_the_initiating_connection() {
    let (handle, _pending, mut rx, _guard) = bidi_handle("elicit-conn");

    assert!(handle.notify_elicitation_complete("eid-1").await);
    let turbomcp_core::JsonRpcMessage::Notification(n) = rx.try_recv().expect("a notification")
    else {
        panic!("expected a notification")
    };
    assert_eq!(n.method, "notifications/elicitation/complete");
    assert_eq!(n.params.unwrap()["elicitationId"], "eid-1");

    // No connection (a handle whose transport never named one) is a no-op,
    // not an error: the notification is a spec MAY.
    let orphan = ClientHandle::bidi(
        Route::default(),
        Arc::new(PendingRequests::default()),
        None,
        ProtocolVersion::V2025_11_25,
    );
    assert!(!orphan.notify_elicitation_complete("eid-1").await);
}

/// The frozen `2026-07-28` deleted `notifications/elicitation/complete`.
/// A draft handle must stay silent rather than emit a notification the
/// client's schema does not define.
#[tokio::test]
async fn elicitation_complete_is_a_no_op_on_the_draft_wire() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let handle = ClientHandle::mrtr(
        Route::to(turbomcp_service::Peer::new("draft-elicit-conn", &tx)),
        None,
        BTreeMap::new(),
        None,
        false,
    );

    assert!(
        !handle.notify_elicitation_complete("eid-1").await,
        "the draft wire has no elicitation/complete"
    );
    assert!(
        rx.try_recv().is_err(),
        "nothing may reach the client on the draft wire"
    );
}

#[tokio::test]
async fn strict_keys_reject_shape_conflict() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::new(),
        None,
        true,
    );
    // First records under `k` and aborts (InputRequired).
    let _ = handle
        .elicit("k", neutral::ElicitParams::new("A", form_schema()))
        .await;
    // Same key, different request shape → strict error (not a warning).
    let err = handle
        .elicit(
            "k",
            neutral::ElicitParams::new(
                "B",
                json!({ "type": "object", "properties": { "other": { "type": "boolean" } } }),
            ),
        )
        .await
        .expect_err("strict keys reject a shape conflict");
    assert!(matches!(err.kind(), McpErrorKind::InvalidParams));
}

// ---- requestState verification edges ------------------------------------

/// A token sealed (with the sealer's own key) around `payload`. Lets a test
/// reach the checks that run after decryption (expiry, shape), which
/// `seal` can't be made to violate.
fn crafted(sealer: &StateSealer, payload: &Value) -> String {
    crafted_bytes(sealer, &serde_json::to_vec(payload).expect("serializable"))
}

#[track_caller]
fn assert_uniform_rejection(result: McpResult<Value>, what: &str) {
    match result {
        Err(e) if matches!(e.kind(), McpErrorKind::InvalidParams) => assert_eq!(
            e.message(),
            "requestState failed verification",
            "{what}: the message must not reveal which check failed"
        ),
        Err(other) => panic!("{what}: expected InvalidParams, got {other:?}"),
        Ok(v) => panic!("{what}: accepted a bad token, yielding {v}"),
    }
}

/// Every malformed shape must fail with the *same* message.
///
/// `requestState` round-trips through the client, so it is attacker-
/// controlled. A forger who can tell "bad base64" from "bad MAC" from
/// "expired" learns which part to keep working on; one uniform rejection
/// tells them nothing. This also pins the length bound, which exists so a
/// huge token is discarded before it is decoded.
#[test]
fn malformed_state_tokens_are_rejected_uniformly() {
    let sealer = StateSealer::new();
    let good = sealer.seal("tools/call", None, &json!({ "a": 1 })).unwrap();
    let body = good.strip_prefix("v2.").unwrap().to_owned();

    for (what, token) in [
        ("empty", String::new()),
        ("no version prefix", body.clone()),
        ("unknown version", format!("v9.{body}")),
        ("the old signed format", format!("v1.{body}.{body}")),
        ("not base64", "v2.~~~~".to_owned()),
        ("shorter than a key id and nonce", "v2.AAAA".to_owned()),
        (
            "over the length bound",
            format!("v2.{}", "A".repeat(2 * DEFAULT_STATE_BYTES)),
        ),
        (
            "sealed, but not JSON",
            crafted_bytes(&sealer, b"not json at all"),
        ),
    ] {
        assert_uniform_rejection(sealer.open("tools/call", None, &token), what);
    }
}

/// As [`crafted`], for a payload that isn't valid JSON.
fn crafted_bytes(sealer: &StateSealer, bytes: &[u8]) -> String {
    sealer.seal_bytes(bytes).expect("sealable")
}

/// The TTL is the replay bound (the mrtr spec's SHOULD). It is the one
/// check `sign` cannot be coaxed into violating, so it needs a crafted
/// token — and the far-future control rules out "the crafted token was
/// simply malformed": identical construction, opposite verdict.
#[test]
fn an_expired_state_is_rejected_and_a_live_one_is_not() {
    let sealer = StateSealer::new();
    let payload = |exp: u64| json!({ "m": "tools/call", "sub": null, "exp": exp, "d": { "n": 7 } });

    assert_uniform_rejection(
        sealer.open("tools/call", None, &crafted(&sealer, &payload(1))),
        "expired in 1970",
    );
    // A century from now, in seconds as `exp` is: far, and on every
    // platform's clock.
    let far = (std::time::SystemTime::now() + std::time::Duration::from_secs(100 * 365 * 86_400))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(
        sealer
            .open("tools/call", None, &crafted(&sealer, &payload(far)))
            .expect("an unexpired crafted token verifies"),
        json!({ "n": 7 }),
        "the control proves the rejection above was the expiry, not the shape"
    );
    // An expiry at the edge of `u64` opens or is refused, depending on the
    // platform's clock range (Windows' is narrower), and never panics.
    let _ = sealer.open("tools/call", None, &crafted(&sealer, &payload(u64::MAX)));
    // A payload with no `exp` at all is treated as expired, not as
    // "unbounded" — the absent field must not become a forever token.
    assert_uniform_rejection(
        sealer.open(
            "tools/call",
            None,
            &crafted(&sealer, &json!({ "m": "tools/call", "sub": null, "d": {} })),
        ),
        "no exp field",
    );
}

// ---- pending server→client requests --------------------------------------

/// Responses that nothing is waiting for are dropped, per JSON-RPC. The
/// interesting case is the *second* delivery for one id: the entry is
/// removed on the first, so a duplicate (or a replayed) response can't
/// resolve a later, unrelated wait that reused the id.
/// An answer counts only from where the request went: the session, or
/// the connection, it was sent on.
#[tokio::test]
async fn an_answer_from_elsewhere_is_ignored() {
    let pending = Arc::new(PendingRequests::default());
    let id = RequestId::from("srv-scoped");
    let (rx, _guard) = pending.register(id.clone(), PendingScope::Stream("session-a".into()));
    assert!(!pending.complete(
        JsonRpcResponse::success(id.clone(), json!({ "from": "b" })),
        &["session-b", "conn-b"]
    ));
    assert!(pending.complete(
        JsonRpcResponse::success(id, json!({ "from": "a" })),
        &["session-a", "conn-a"]
    ));
    assert_eq!(rx.await.unwrap().result, Some(json!({ "from": "a" })));
}

/// A task's question to its client is answered only by the task's owner:
/// the same principal from any session, or, for an anonymous task, only an
/// unauthenticated response.
#[tokio::test]
async fn a_tasks_question_is_answered_only_by_its_owner() {
    let pending = Arc::new(PendingRequests::default());
    let answer =
        |id: &RequestId, who: &str| JsonRpcResponse::success(id.clone(), json!({ "from": who }));

    let id = RequestId::from("task-of-ada");
    let (rx, _guard) = pending.register(id.clone(), PendingScope::Principal("iss|ada".into()));
    assert!(!pending.complete_for(answer(&id, "bob"), &["session-ada"], Some("iss|bob")));
    assert!(!pending.complete_for(answer(&id, "anyone"), &["session-ada"], None));
    assert!(pending.complete_for(answer(&id, "ada"), &["another-session"], Some("iss|ada")));
    assert_eq!(rx.await.unwrap().result, Some(json!({ "from": "ada" })));

    let id = RequestId::from("anonymous-task");
    let (rx, _guard) = pending.register(id.clone(), PendingScope::Anonymous);
    assert!(!pending.complete_for(answer(&id, "ada"), &[], Some("iss|ada")));
    assert!(pending.complete_for(answer(&id, "anyone"), &[], None));
    assert_eq!(rx.await.unwrap().result, Some(json!({ "from": "anyone" })));
}

/// The state a round signs carries the answers from earlier rounds and the
/// ones this round used, and nothing else: an answer to a question nobody
/// asked doesn't ride along in every later round's state.
#[tokio::test]
async fn the_signed_state_carries_only_answers_carried_or_used() {
    let caps = || Some(Arc::new(json!({ "elicitation": {} })));
    let accept = || json!({ "action": "accept", "content": { "answer": "yes" } });
    let ask = |keys: &[&'static str]| {
        keys.iter()
            .map(|key| (*key, neutral::ElicitParams::new(*key, form_schema())))
            .collect::<Vec<_>>()
    };
    // Round one asks "first" and "second"; the client answers "first", and
    // "stray", which nothing asked.
    let one = ClientHandle::mrtr(
        Route::default(),
        caps(),
        BTreeMap::from([
            ("first".to_owned(), accept()),
            ("stray".to_owned(), accept()),
        ]),
        None,
        false,
    );
    one.elicit_all(ask(&["first", "second"]))
        .await
        .expect_err("second is unanswered");
    // Round two answers "second". "first" comes from the state; "stray"
    // wasn't kept, so a question with its key is asked afresh.
    let two = ClientHandle::mrtr(
        Route::default(),
        caps(),
        BTreeMap::from([("second".to_owned(), accept())]),
        one.state_out(),
        false,
    );
    two.elicit_all(ask(&["first", "second", "stray"]))
        .await
        .expect_err("stray was never kept");
    assert_eq!(two.collected().keys().collect::<Vec<_>>(), ["stray"]);
}

#[tokio::test]
async fn pending_requests_deliver_once_and_ignore_the_rest() {
    let pending = Arc::new(PendingRequests::default());
    let id = RequestId::from("srv-1");

    assert!(
        !pending.complete_unscoped(JsonRpcResponse::success(id.clone(), json!({}))),
        "nothing registered → dropped"
    );

    let (rx, guard) = pending.register(id.clone(), PendingScope::Any);
    assert!(pending.complete_unscoped(JsonRpcResponse::success(id.clone(), json!({ "ok": true }))));
    assert_eq!(rx.await.unwrap().result, Some(json!({ "ok": true })));
    assert!(
        !pending.complete_unscoped(JsonRpcResponse::success(id.clone(), json!({}))),
        "the entry is consumed by the first delivery"
    );
    drop(guard);

    // The guard's job: a handler that goes away (cancelled, timed out)
    // must not leave its slot behind for a late response to land in.
    let (_rx, guard) = pending.register(id.clone(), PendingScope::Any);
    drop(guard);
    assert!(
        !pending.complete_unscoped(JsonRpcResponse::success(id, json!({}))),
        "dropping the guard unregisters the wait"
    );
}

// ---- inline bidi (the 2025-11-25 path) -----------------------------------

/// A bidi handle on a fresh outbound connection, plus the channel a fake
/// client reads the server's request from.
fn bidi_handle(
    connection: &str,
) -> (
    ClientHandle,
    Arc<PendingRequests>,
    tokio::sync::mpsc::Receiver<turbomcp_core::JsonRpcMessage>,
    tokio::sync::mpsc::Sender<turbomcp_core::JsonRpcMessage>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let pending = Arc::new(PendingRequests::default());
    let handle = ClientHandle::bidi(
        Route::to(turbomcp_service::Peer::new(connection, &tx)),
        Arc::clone(&pending),
        // A fully-capable client, URL mode included — the bidi tests drive
        // both elicitation modes.
        Some(Arc::new(json!({
            "elicitation": { "form": {}, "url": {} },
            "sampling": { "context": {}, "tools": {} },
            "roots": {}
        }))),
        ProtocolVersion::V2025_11_25,
    );
    (handle, pending, rx, tx)
}

/// Pull the one server→client request off `rx`.
async fn next_request(
    rx: &mut tokio::sync::mpsc::Receiver<turbomcp_core::JsonRpcMessage>,
) -> JsonRpcRequest {
    match rx.recv().await.expect("a server→client request") {
        turbomcp_core::JsonRpcMessage::Request(r) => r,
        other => panic!("expected a request, got {other:?}"),
    }
}

/// The client answering with a JSON-RPC *error* must surface as a handler
/// error that names the code and message — an operator reading the tool's
/// failure needs to know the client refused, and why.
#[tokio::test]
async fn a_client_error_answer_reaches_the_handler_with_code_and_message() {
    let (handle, pending, mut rx, _guard) = bidi_handle("bidi-err");
    let task = tokio::spawn(async move {
        handle
            .elicit("k", neutral::ElicitParams::new("?", form_schema()))
            .await
    });

    let req = next_request(&mut rx).await;
    pending.complete_unscoped(JsonRpcResponse::error(
        req.id,
        turbomcp_core::JsonRpcError {
            code: turbomcp_core::codes::METHOD_NOT_FOUND,
            message: "elicitation unsupported".into(),
            data: None,
        },
    ));

    // The client's error itself, code and all, for the handler to act on
    // (and to relay unchanged).
    let err = task.await.unwrap().expect_err("the client refused");
    assert_eq!(
        err.jsonrpc_code(&ProtocolVersion::V2025_11_25),
        turbomcp_core::codes::METHOD_NOT_FOUND
    );
    assert!(
        err.to_string().contains("elicitation unsupported"),
        "no reason in: {err}"
    );
}

/// A frame with neither `result` nor `error` is malformed but wire-legal
/// to *parse* (both fields default to `None`), so the handler must get a
/// clean error rather than hanging until the 2-minute timeout.
#[tokio::test]
async fn an_empty_client_answer_is_an_error_not_a_hang() {
    let (handle, pending, mut rx, _guard) = bidi_handle("bidi-empty");
    let task = tokio::spawn(async move {
        handle
            .elicit("k", neutral::ElicitParams::new("?", form_schema()))
            .await
    });

    let req = next_request(&mut rx).await;
    pending.complete_unscoped(JsonRpcResponse {
        jsonrpc: turbomcp_core::JsonRpcVersion::V2,
        id: Some(req.id),
        result: None,
        error: None,
    });

    let err = task.await.unwrap().expect_err("neither result nor error");
    assert!(
        matches!(err.kind(), McpErrorKind::Internal) && err.message().contains("empty response")
    );
}

/// No server→client channel (the GET stream was never opened, or the pipe
/// died) is a transport error naming the fix, not a silent stall.
#[tokio::test]
async fn an_elicit_with_no_server_to_client_channel_fails_fast() {
    let pending = Arc::new(PendingRequests::default());
    let handle = ClientHandle::bidi(
        Route::default(),
        pending,
        Some(Arc::new(json!({ "elicitation": {} }))),
        ProtocolVersion::V2025_11_25,
    );
    let err = handle
        .elicit("k", neutral::ElicitParams::new("?", form_schema()))
        .await
        .expect_err("nothing to write to");
    assert!(
        matches!(err.kind(), McpErrorKind::Transport) && err.message().contains("GET stream"),
        "{err:?}"
    );
}

/// The handler must not block forever on a client that accepts the request
/// and then never answers.
#[tokio::test(start_paused = true)]
async fn an_unanswered_inline_request_times_out() {
    let (handle, _pending, mut rx, _guard) = bidi_handle("bidi-timeout");
    let task = tokio::spawn(async move {
        handle
            .elicit("k", neutral::ElicitParams::new("?", form_schema()))
            .await
    });
    let _req = next_request(&mut rx).await;
    // Paused time auto-advances once nothing is runnable, so this is
    // instant rather than the inline-request timeout of wall clock.
    let err = task.await.unwrap().expect_err("the client never answered");
    assert!(matches!(err.kind(), McpErrorKind::Timeout), "{err:?}");
}

/// `elicit_all` has no batched form on the inline path — there is no
/// abort to batch — so it degrades to one request at a time, in order.
#[tokio::test]
async fn elicit_all_degrades_to_sequential_requests_on_the_inline_path() {
    let (handle, pending, mut rx, _guard) = bidi_handle("bidi-all");
    let task = tokio::spawn(async move {
        handle
            .elicit_all(vec![
                ("first", neutral::ElicitParams::new("A", form_schema())),
                ("second", neutral::ElicitParams::new("B", form_schema())),
            ])
            .await
    });

    let first = next_request(&mut rx).await;
    assert_eq!(first.params.as_ref().unwrap()["message"], "A");
    assert!(
        rx.try_recv().is_err(),
        "the second request must wait for the first to be answered"
    );
    pending.complete_unscoped(JsonRpcResponse::success(
        first.id,
        json!({ "action": "accept", "content": { "n": 1 } }),
    ));

    let second = next_request(&mut rx).await;
    assert_eq!(second.params.as_ref().unwrap()["message"], "B");
    pending.complete_unscoped(JsonRpcResponse::success(
        second.id,
        json!({ "action": "decline" }),
    ));

    let outcomes = task.await.unwrap().expect("both answered");
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].content["n"], 1);
    assert_eq!(outcomes[1].action, neutral::ElicitAction::Decline);
}

// ---- MRTR batching -------------------------------------------------------

/// The point of `elicit_all`: every missing input is recorded
/// in **one** abort, so the client makes one round trip instead of N.
#[tokio::test]
async fn elicit_all_records_every_missing_request_in_one_abort() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::from([("first".to_owned(), json!({ "action": "accept" }))]),
        None,
        false,
    );
    let err = handle
        .elicit_all(vec![
            ("first", neutral::ElicitParams::new("A", form_schema())),
            ("second", neutral::ElicitParams::new("B", form_schema())),
            ("third", neutral::ElicitParams::new("C", form_schema())),
        ])
        .await
        .expect_err("two of three are missing");
    assert!(err.is_input_required());

    let collected = handle.collected();
    assert_eq!(
        collected.keys().collect::<Vec<_>>(),
        ["second", "third"],
        "an already-answered key must not be asked again: {collected:?}"
    );
}

/// Once every answer is present the retry resolves inline — no second
/// abort, which is what makes re-execution terminate.
#[tokio::test]
async fn elicit_all_returns_inline_once_every_answer_is_present() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::from([
            (
                "a".to_owned(),
                json!({ "action": "accept", "content": { "n": 1 } }),
            ),
            ("b".to_owned(), json!({ "action": "cancel" })),
        ]),
        None,
        false,
    );
    let outcomes = handle
        .elicit_all(vec![
            ("a", neutral::ElicitParams::new("A", form_schema())),
            ("b", neutral::ElicitParams::new("B", form_schema())),
        ])
        .await
        .expect("all cached");
    assert_eq!(outcomes[0].content["n"], 1);
    assert_eq!(outcomes[1].action, neutral::ElicitAction::Cancel);
    assert!(
        handle.collected().is_empty(),
        "a fully-answered batch records nothing"
    );
}

/// Tool-enabled sampling needs `sampling.tools`, and context needs
/// `sampling.context`.
///
/// "Servers MUST NOT send tool-enabled sampling requests to Clients that
/// have not declared support for tool use." The capability a request needs
/// depends on what the request carries, so it is read off the params.
#[tokio::test]
async fn tool_enabled_sampling_needs_the_declared_sub_capability() {
    let plain = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "sampling": {} }))),
        BTreeMap::new(),
        None,
        false,
    );
    let offered = alloc_tool();
    for (label, params, want) in [
        (
            "tools",
            neutral::CreateMessageParams::new(Vec::new(), 16).with_tools(vec![offered.clone()]),
            "sampling.tools",
        ),
        (
            "toolChoice",
            neutral::CreateMessageParams::new(Vec::new(), 16)
                .with_tool_choice(neutral::ToolChoice::Auto),
            "sampling.tools",
        ),
        (
            "includeContext",
            neutral::CreateMessageParams::new(Vec::new(), 16)
                .with_include_context(neutral::IncludeContext::AllServers),
            "sampling.context",
        ),
    ] {
        let err = plain
            .create_message("k", params)
            .await
            .expect_err("undeclared sub-capability");
        assert!(
            matches!(err.kind(), McpErrorKind::MissingRequiredCapability(c) if c == want),
            "{label} -> {err:?}"
        );
    }
    // Plain sampling, and the undeclared-safe context value, still go out.
    for params in [
        neutral::CreateMessageParams::new(Vec::new(), 16),
        neutral::CreateMessageParams::new(Vec::new(), 16)
            .with_include_context(neutral::IncludeContext::None),
    ] {
        assert!(matches!(
            plain.create_message("k", params).await,
            Err(e) if e.is_input_required()
        ));
    }
    // And a client that declared tools gets them.
    let agentic = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "sampling": { "tools": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    assert!(matches!(
        agentic
            .create_message(
                "k",
                neutral::CreateMessageParams::new(Vec::new(), 16).with_tools(vec![offered])
            )
            .await,
        Err(e) if e.is_input_required()
    ));
}

/// A request carrying both tools and `includeContext` needs both promises;
/// only `sampling.tools` used to be checked.
#[tokio::test]
async fn a_request_needing_two_sampling_capabilities_checks_both() {
    let tools_only = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "sampling": { "tools": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    let both = neutral::CreateMessageParams::new(Vec::new(), 16)
        .with_tools(vec![alloc_tool()])
        .with_include_context(neutral::IncludeContext::ThisServer);
    let err = tools_only.create_message("k", both).await.unwrap_err();
    assert!(
        matches!(err.kind(), McpErrorKind::MissingRequiredCapability(c) if c == "sampling.context"),
        "{err:?}"
    );
}

/// "Servers SHOULD validate received data matches the requested schema."
/// An accepted form is entirely client-supplied; on MRTR it is whatever
/// the client put in `inputResponses`.
#[cfg(feature = "schema-validation")]
#[tokio::test]
async fn an_accepted_answer_that_misses_the_schema_is_refused() {
    let schema = json!({
        "type": "object",
        "properties": { "age": { "type": "integer", "minimum": 0 } },
        "required": ["age"]
    });
    let answered = |content: Value| {
        ClientHandle::mrtr(
            Route::default(),
            Some(Arc::new(json!({ "elicitation": {} }))),
            BTreeMap::from([(
                "age".to_owned(),
                json!({ "action": "accept", "content": content }),
            )]),
            None,
            false,
        )
    };
    let bad = answered(json!({ "age": "DROP TABLE" }))
        .elicit("age", neutral::ElicitParams::new("Age?", schema.clone()))
        .await
        .unwrap_err();
    assert!(matches!(bad.kind(), McpErrorKind::InvalidParams), "{bad:?}");

    let good = answered(json!({ "age": 41 }))
        .elicit("age", neutral::ElicitParams::new("Age?", schema.clone()))
        .await
        .unwrap();
    assert!(good.accepted());

    // A decline carries no content to check.
    let declined = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::from([("age".to_owned(), json!({ "action": "decline" }))]),
        None,
        false,
    );
    assert!(
        !declined
            .elicit("age", neutral::ElicitParams::new("Age?", schema))
            .await
            .unwrap()
            .accepted()
    );
}

#[cfg(feature = "schema-validation")]
#[test]
fn elicitation_schema_validation_fails_offline_on_external_refs() {
    let accepted = json!({ "action": "accept", "content": { "x": "ok" } });
    let https_relative = json!({
        "$id": "https://127.0.0.1:9/base/schema.json",
        "type": "object",
        "properties": { "x": { "$ref": "other.json" } }
    });
    let file_ref = json!({
        "type": "object",
        "properties": { "x": { "$ref": "file:///etc/hosts" } }
    });
    for schema in [https_relative, file_ref] {
        let err =
            super::handle::checked_outcome(&neutral::ElicitParams::new("test", schema), &accepted)
                .expect_err("external $ref in requestedSchema must fail offline");
        assert!(
            matches!(err.kind(), McpErrorKind::Internal)
                && err.message().contains("Retrieval is disabled"),
            "{err:?}"
        );
    }
}

/// `elicit_all` on MRTR used to skip the form-subset check `elicit` makes,
/// so an unrenderable form went out batched in `inputRequests`.
#[tokio::test]
async fn elicit_all_refuses_an_unrenderable_form_like_elicit_does() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::new(),
        None,
        false,
    );
    let nested = json!({
        "type": "object",
        "properties": { "tags": { "type": "array", "items": { "type": "object" } } }
    });
    let err = handle
        .elicit_all(vec![("a", neutral::ElicitParams::new("?", nested))])
        .await
        .unwrap_err();
    assert!(matches!(err.kind(), McpErrorKind::InvalidParams), "{err:?}");
    assert!(handle.collected().is_empty(), "nothing went out");
}

/// A one-tool catalogue for the sampling tests.
fn alloc_tool() -> neutral::Tool {
    neutral::Tool::new("echo", json!({ "type": "object" }))
}

/// A client that named its modes and left `form` out is not sent a form.
///
/// "Clients declaring the `elicitation` capability MUST support at least
/// one mode", so `{"elicitation": {"url": {}}}` is a legal declaration by a
/// client that renders nothing — and a form strands the user there exactly
/// as an undeclared capability would. Bare `elicitation` still means forms,
/// on every revision: `2025-06-18` has no sub-capabilities to name, and a
/// later client that named none has said nothing to the contrary.
#[tokio::test]
async fn a_url_only_client_is_not_sent_a_form() {
    let url_only = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": { "url": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    let err = url_only
        .elicit("k", neutral::ElicitParams::new("?", form_schema()))
        .await
        .expect_err("this client renders no forms");
    assert!(
        matches!(err.kind(), McpErrorKind::MissingRequiredCapability(c) if c == "elicitation.form"),
        "{err:?}"
    );

    // Declaring the mode, or naming none at all, both get forms.
    for caps in [
        json!({ "elicitation": { "form": {} } }),
        json!({ "elicitation": {} }),
    ] {
        let handle = ClientHandle::mrtr(
            Route::default(),
            Some(Arc::new(caps.clone())),
            BTreeMap::new(),
            None,
            false,
        );
        assert!(
            matches!(
                handle
                    .elicit("k", neutral::ElicitParams::new("?", form_schema()))
                    .await,
                Err(e) if e.is_input_required()
            ),
            "{caps}"
        );
    }

    // And `2025-06-18` has no sub-capabilities to name, so a sub-capability
    // can never be required of it.
    let older = ClientHandle::bidi(
        Route::default(),
        Arc::new(PendingRequests::default()),
        Some(Arc::new(json!({ "elicitation": {} }))),
        ProtocolVersion::V2025_06_18,
    );
    let err = older
        .elicit("k", neutral::ElicitParams::new("?", form_schema()))
        .await
        .expect_err("no writer is registered");
    assert!(matches!(err.kind(), McpErrorKind::Transport), "{err:?}");
}

/// A form a client cannot render never leaves the server, and neither does
/// a URL it cannot navigate to.
///
/// Both are things the user would otherwise meet as silence: an empty form
/// with no explanation, or a link that resolves against whatever the
/// client's own UI happens to be.
#[tokio::test]
async fn an_unrenderable_elicitation_is_refused_before_it_is_sent() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(
            json!({ "elicitation": { "form": {}, "url": {} } }),
        )),
        BTreeMap::new(),
        None,
        false,
    );

    // "Form mode elicitation schemas are limited to flat objects with
    // primitive properties only."
    let nested = json!({
        "type": "object",
        "properties": { "address": { "type": "object", "properties": {} } },
    });
    let err = handle
        .elicit("k", neutral::ElicitParams::new("?", nested))
        .await
        .expect_err("a nested schema is outside the subset");
    assert!(
        matches!(err.kind(), McpErrorKind::InvalidParams) && err.message().contains("address"),
        "{err:?}"
    );

    // "The `url` parameter MUST contain a valid URL."
    for bad in [
        "not a url",
        "/relative/path",
        "javascript:alert(1)",
        "https:no-host",
        "https:///path",
        "ftp://files.example/x",
    ] {
        let err = handle
            .elicit_url("k", neutral::ElicitUrlParams::new("Sign in", bad))
            .await
            .expect_err("not somewhere to send a user");
        assert!(
            matches!(err.kind(), McpErrorKind::InvalidParams),
            "{bad}: {err:?}"
        );
    }

    // A real one gets as far as being recorded for the retry (schemes are
    // case-insensitive).
    assert!(matches!(
        handle
            .elicit_url(
                "k",
                neutral::ElicitUrlParams::new("Sign in", "HTTPS://auth.example/go")
            )
            .await,
        Err(e) if e.is_input_required()
    ));
    assert!(matches!(
        handle
            .elicit_url(
                "k",
                neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go")
            )
            .await,
        Err(e) if e.is_input_required()
    ));
}

/// `2025-06-18` has no agentic sampling and no multi-block messages.
///
/// Before the handle knew its revision, `Bidi` meant "legacy" and both
/// wires got the `2025-11-25` shape: a `2025-06-18` client was handed
/// `tools`, `toolChoice` and content arrays its schema does not define.
#[tokio::test]
async fn the_2025_06_18_wire_refuses_what_it_cannot_express() {
    let caps = json!({ "sampling": { "tools": {}, "context": {} } });
    let older = ClientHandle::bidi(
        Route::default(),
        Arc::new(PendingRequests::default()),
        Some(Arc::new(caps.clone())),
        ProtocolVersion::V2025_06_18,
    );
    let multi = neutral::SamplingMessage::new(
        neutral::Role::User,
        vec![
            neutral::SamplingContent::text("look at this"),
            neutral::SamplingContent::image("aGk=", "image/png"),
        ],
    );
    for params in [
        neutral::CreateMessageParams::new(Vec::new(), 16).with_tools(vec![alloc_tool()]),
        neutral::CreateMessageParams::new(vec![multi.clone()], 16),
    ] {
        let err = older
            .create_message("k", params)
            .await
            .expect_err("2025-06-18 cannot carry this");
        assert!(
            matches!(err.kind(), McpErrorKind::InvalidParams)
                && err.message().contains("2025-06-18"),
            "{err:?}"
        );
    }

    // The same requests are fine on 2025-11-25: they get as far as the
    // missing server→client channel, which is the next failure along.
    let newer = ClientHandle::bidi(
        Route::default(),
        Arc::new(PendingRequests::default()),
        Some(Arc::new(caps)),
        ProtocolVersion::V2025_11_25,
    );
    for params in [
        neutral::CreateMessageParams::new(Vec::new(), 16).with_tools(vec![alloc_tool()]),
        neutral::CreateMessageParams::new(vec![multi], 16),
    ] {
        let err = newer
            .create_message("k", params)
            .await
            .expect_err("no writer is registered");
        assert!(matches!(err.kind(), McpErrorKind::Transport), "{err:?}");
    }
}

/// The spec's two tool-use MUSTs are enforced before anything is sent.
#[tokio::test]
async fn an_unbalanced_tool_conversation_never_reaches_the_client() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "sampling": { "tools": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    let call = neutral::SamplingMessage::new(
        neutral::Role::Assistant,
        vec![neutral::SamplingContent::tool_use(neutral::ToolUse::new(
            "call-1", "echo",
        ))],
    );

    // A tool call the conversation never answers.
    let err = handle
        .create_message(
            "k",
            neutral::CreateMessageParams::new(vec![call.clone()], 16),
        )
        .await
        .expect_err("unanswered tool call");
    assert!(
        matches!(err.kind(), McpErrorKind::InvalidParams)
            && err.message().contains("never answers"),
        "{err:?}"
    );

    // An answer that mixes a tool result with other content.
    let mixed = neutral::SamplingMessage::new(
        neutral::Role::User,
        vec![
            neutral::SamplingContent::tool_result(neutral::ToolResult::new(
                "call-1",
                vec![neutral::Content::text("42")],
            )),
            neutral::SamplingContent::text("and also"),
        ],
    );
    let err = handle
        .create_message(
            "k",
            neutral::CreateMessageParams::new(vec![call.clone(), mixed], 16),
        )
        .await
        .expect_err("mixed tool-result message");
    assert!(
        matches!(err.kind(), McpErrorKind::InvalidParams)
            && err.message().contains("must carry nothing else"),
        "{err:?}"
    );

    // Balanced: the call is answered by a results-only message, so the
    // request gets as far as being recorded for the retry.
    let answer = neutral::SamplingMessage::new(
        neutral::Role::User,
        vec![neutral::SamplingContent::tool_result(
            neutral::ToolResult::new("call-1", vec![neutral::Content::text("42")]),
        )],
    );
    assert!(matches!(
        handle
            .create_message(
                "k",
                neutral::CreateMessageParams::new(vec![call, answer], 16)
            )
            .await,
        Err(e) if e.is_input_required()
    ));
}

/// A form-only client is not sent somewhere it cannot go.
///
/// `elicitation` and `elicitation.url` are different declarations: the
/// sub-capability says the client can hand the user off to a consent page.
/// Checking only the top-level key sent URL mode to clients that render
/// forms and nothing else, which strands the interaction exactly as
/// sending an undeclared capability would.
#[tokio::test]
async fn url_mode_is_refused_when_only_form_was_declared() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": { "form": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    let err = handle
        .elicit_url(
            "k",
            neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go"),
        )
        .await
        .expect_err("a form-only client cannot open a URL");
    assert!(
        matches!(err.kind(), McpErrorKind::MissingRequiredCapability(c) if c == "elicitation.url"),
        "{err:?}"
    );
    // Form mode still works: `2025-06-18` has no sub-capabilities at all,
    // so bare `elicitation` has to keep meaning "I can render a form".
    let form_only = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::new(),
        None,
        false,
    );
    assert!(matches!(
        form_only
            .elicit("k", neutral::ElicitParams::new("?", form_schema()))
            .await,
        Err(e) if e.is_input_required()
    ));
}

/// URL-mode elicitation resolves from the retry's cached response too —
/// the path a real OAuth consent round trip returns on.
#[tokio::test]
async fn elicit_url_resolves_from_the_retry_response() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": { "url": {} } }))),
        BTreeMap::from([("k".to_owned(), json!({ "action": "accept" }))]),
        None,
        false,
    );
    let outcome = handle
        .elicit_url(
            "k",
            neutral::ElicitUrlParams::new("Sign in", "https://auth.example/go"),
        )
        .await
        .expect("the cached answer resolves it");
    assert!(outcome.accepted());
}

// ---- sampling / roots ----------------------------------------------------

/// Both are gated on the client's declared capability and both record the
/// spec's method name — a typo here is a request no client can answer.
#[tokio::test]
async fn sampling_and_roots_record_their_spec_methods() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "sampling": {}, "roots": {} }))),
        BTreeMap::new(),
        None,
        false,
    );
    assert!(matches!(
        handle
            .create_message(
                "s",
                neutral::CreateMessageParams::new(
                    vec![neutral::SamplingMessage::text(neutral::Role::User, "hi")],
                    64,
                ),
            )
            .await,
        Err(e) if e.is_input_required()
    ));
    assert!(matches!(
        handle.list_roots("r").await,
        Err(e) if e.is_input_required()
    ));

    let collected = handle.collected();
    assert_eq!(collected["s"]["method"], "sampling/createMessage");
    assert_eq!(
        collected["s"]["params"],
        json!({
            "messages": [{ "role": "user", "content": { "type": "text", "text": "hi" } }],
            "maxTokens": 64,
        }),
        "a lone content block renders bare, which every revision reads"
    );
    assert_eq!(collected["r"]["method"], "roots/list");

    // Undeclared is refused (SEP-2322 MUST NOT), per capability.
    let bare = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "roots": {} }))),
        BTreeMap::new(),
        None,
        false,
    );
    assert!(matches!(
        bare.create_message("s", neutral::CreateMessageParams::new(Vec::new(), 16))
            .await,
        Err(e) if matches!(e.kind(), McpErrorKind::MissingRequiredCapability(c) if c == "sampling")
    ));
}

// ---- task-mediated delivery (SEP-2663) -----------------------------------

/// A `tools/call` offered for augmentation that never became a task (it
/// ran synchronously) has nowhere to put an input request. The handler
/// must learn that, not wait on a slot nobody will fill.
#[tokio::test]
async fn a_task_mediated_handle_that_never_became_a_task_reports_it() {
    let handle = ClientHandle::task_mediated(
        Some(Arc::new(json!({ "elicitation": {} }))),
        crate::task_handle::TaskSlot::default(),
        ProtocolVersion::V2026_07_28,
    );
    let err = handle
        .elicit("k", neutral::ElicitParams::new("?", form_schema()))
        .await
        .expect_err("it never became a task");
    assert!(
        matches!(err.kind(), McpErrorKind::Internal)
            && err.message().contains("never became a task"),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_task_mediated_handle_asks_through_its_task() {
    use crate::tasks::{NewTask, TaskBackend, TaskOwner, TaskStore};

    let store: Arc<dyn TaskBackend> = Arc::new(TaskStore::default());
    let cancel = turbomcp_core::CancellationToken::new();
    let task = store
        .create(&TaskOwner::Anonymous, NewTask::new(None), cancel.clone())
        .await
        .unwrap();
    let slot = crate::task_handle::TaskSlot::default();
    slot.set(crate::TaskLink::new(
        Arc::clone(&store),
        task.task_id.clone(),
        cancel,
    ))
    .expect("empty slot");

    // The client: answer each request the task shows, echoing its key.
    let client = {
        let store = Arc::clone(&store);
        let id = task.task_id.clone();
        tokio::spawn(async move {
            let mut answered = 0;
            while answered < 3 {
                let snapshot = store.get(&TaskOwner::Anonymous, &id).await.unwrap();
                let mut answers = Map::new();
                for (key, request) in &snapshot.input_requests {
                    assert_eq!(request["method"], "elicitation/create");
                    answers.insert(
                        key.clone(),
                        json!({ "action": "accept", "content": { "via": key } }),
                    );
                }
                answered += answers.len();
                store
                    .provide_input(&TaskOwner::Anonymous, &id, &answers)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };

    let handle = ClientHandle::task_mediated(
        Some(Arc::new(json!({ "elicitation": {} }))),
        slot,
        ProtocolVersion::V2026_07_28,
    );
    let outcome = handle
        .elicit("k", neutral::ElicitParams::new("?", form_schema()))
        .await
        .expect("the client answered");
    assert_eq!(outcome.content["via"], "k");

    // `elicit_all` resolves through the task one at a time as well.
    let outcomes = handle
        .elicit_all(vec![
            ("a", neutral::ElicitParams::new("A", form_schema())),
            ("b", neutral::ElicitParams::new("B", form_schema())),
        ])
        .await
        .expect("both answered");
    assert_eq!(outcomes[0].content["via"], "a");
    assert_eq!(outcomes[1].content["via"], "b");
    tokio::time::timeout(Duration::from_secs(5), client)
        .await
        .expect("the client finished")
        .unwrap();
}

/// A handle built for a path with no client channel at all (e.g. stdio
/// `tools/list`) reports the reason it was constructed with, and reports
/// it the same way for every interaction.
#[tokio::test]
async fn an_unavailable_handle_reports_its_reason() {
    let handle = ClientHandle::unavailable("no client channel on this path");
    for err in [
        handle
            .elicit("k", neutral::ElicitParams::new("?", form_schema()))
            .await
            .expect_err("unavailable"),
        handle
            .elicit_all(vec![("k", neutral::ElicitParams::new("?", form_schema()))])
            .await
            .expect_err("unavailable"),
    ] {
        assert!(
            matches!(err.kind(), McpErrorKind::Internal)
                && err.message() == "no client channel on this path",
            "{err:?}"
        );
    }
}

// ---- resume state --------------------------------------------------------

/// `store_state`/`load_state` are the typed face of `requestState`: the
/// handler stashes a step marker before aborting and reads it back on the
/// re-execution.
#[test]
fn stored_state_round_trips_and_a_shape_mismatch_is_a_param_error() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct Resume {
        step: u8,
        order: String,
    }

    let handle = ClientHandle::mrtr(Route::default(), None, BTreeMap::new(), None, false);
    assert!(
        handle.load_state::<Resume>().unwrap().is_none(),
        "a first execution has no inbound state"
    );
    handle
        .store_state(&Resume {
            step: 2,
            order: "o-1".into(),
        })
        .unwrap();
    let out = handle.state_out().expect("stored");

    // The retry: the dispatcher hands the verified blob back.
    let retry = ClientHandle::mrtr(Route::default(), None, BTreeMap::new(), Some(out), false);
    assert_eq!(
        retry.load_state::<Resume>().unwrap(),
        Some(Resume {
            step: 2,
            order: "o-1".into()
        })
    );
    // Deploying a handler whose state type changed shape must be a clean
    // param error, not a panic in the middle of a retry.
    assert!(matches!(
        retry.load_state::<Vec<u8>>(),
        Err(e) if matches!(e.kind(), McpErrorKind::InvalidParams)
    ));
    // An explicit JSON null is "no state", the same as absent.
    let null_state = ClientHandle::mrtr(
        Route::default(),
        None,
        BTreeMap::new(),
        Some(Value::Null),
        false,
    );
    assert!(null_state.load_state::<Resume>().unwrap().is_none());
}

/// "Store once, load on retry": a round that reads the state without
/// storing it again must still pass it on. It used to start each round
/// empty, so the third execution of a two-question handler saw no state
/// and redid whatever the first had done.
#[test]
fn resume_state_survives_a_round_that_does_not_store_it() {
    let first = ClientHandle::mrtr(Route::default(), None, BTreeMap::new(), None, false);
    first.store_state(&"created-record-7").unwrap();
    let second = ClientHandle::mrtr(
        Route::default(),
        None,
        BTreeMap::new(),
        first.state_out(),
        false,
    );
    assert_eq!(
        second.load_state::<String>().unwrap().as_deref(),
        Some("created-record-7")
    );
    // Round two only reads it.
    let third = ClientHandle::mrtr(
        Route::default(),
        None,
        BTreeMap::new(),
        second.state_out(),
        false,
    );
    assert_eq!(
        third.load_state::<String>().unwrap().as_deref(),
        Some("created-record-7")
    );

    third.clear_state();
    let fourth = ClientHandle::mrtr(
        Route::default(),
        None,
        BTreeMap::new(),
        third.state_out(),
        false,
    );
    assert!(
        fourth.load_state::<String>().unwrap().is_none(),
        "cleared means gone"
    );
}

// ---- elicit response parsing ---------------------------------------------

/// A client that returns content alongside a decline/cancel must not have
/// it surface: the handler branches on `accepted()`, and content that
/// outlived a refusal is exactly the input a handler would wrongly trust.
#[test]
fn a_refused_elicitation_drops_any_content() {
    for action in ["decline", "cancel"] {
        let outcome =
            parse_elicit_outcome(&json!({ "action": action, "content": { "secret": "leaked" } }))
                .expect("a well-formed refusal");
        assert!(!outcome.accepted());
        assert!(
            outcome.content.is_empty(),
            "{action} must carry no content: {:?}",
            outcome.content
        );
    }
}

#[test]
fn a_malformed_elicit_response_is_a_param_error() {
    for raw in [
        json!({ "action": "maybe" }),
        json!({ "action": 7 }),
        json!({ "content": {} }),
        json!("accept"),
    ] {
        assert!(
            matches!(parse_elicit_outcome(&raw), Err(e) if matches!(e.kind(), McpErrorKind::InvalidParams)),
            "accepted a malformed response: {raw}"
        );
    }
}

#[tokio::test]
async fn non_strict_keys_only_warn_on_conflict() {
    let handle = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": {} }))),
        BTreeMap::new(),
        None,
        false,
    );
    let _ = handle
        .elicit("k", neutral::ElicitParams::new("A", form_schema()))
        .await;
    // A conflicting reshape aborts with InputRequired (warn), not InvalidParams.
    let err = handle
        .elicit(
            "k",
            neutral::ElicitParams::new(
                "B",
                json!({ "type": "object", "properties": { "other": { "type": "boolean" } } }),
            ),
        )
        .await
        .expect_err("still aborts");
    assert!(err.is_input_required());
}

/// `can_elicit` and its siblings answer exactly what the request methods
/// enforce: `true` whenever the call would not be refused for want of the
/// capability, on every handle kind and revision, including the version
/// rule for what bare `elicitation` means.
#[tokio::test]
async fn capability_checks_agree_with_the_requests_they_gate() {
    let declarations = [
        json!({}),
        json!({ "elicitation": {} }),
        json!({ "elicitation": { "form": {} } }),
        json!({ "elicitation": { "url": {} } }),
        json!({ "elicitation": { "form": {}, "url": {} } }),
        json!({ "sampling": {}, "roots": {} }),
        json!({ "sampling": { "tools": {} } }),
    ];
    fn refused<T>(result: &McpResult<T>) -> bool {
        matches!(result, Err(e) if matches!(e.kind(), McpErrorKind::MissingRequiredCapability(_)))
    }
    for caps in declarations {
        let mut handles = vec![ClientHandle::mrtr(
            Route::default(),
            Some(Arc::new(caps.clone())),
            BTreeMap::new(),
            None,
            false,
        )];
        for version in [ProtocolVersion::V2025_11_25, ProtocolVersion::V2025_06_18] {
            handles.push(ClientHandle::bidi(
                Route::default(),
                Arc::new(PendingRequests::default()),
                Some(Arc::new(caps.clone())),
                version,
            ));
        }
        for handle in handles {
            let form = handle
                .elicit("f", neutral::ElicitParams::new("?", form_schema()))
                .await;
            assert_eq!(
                handle.can_elicit(),
                !refused(&form),
                "{caps} {:?}",
                form.err()
            );
            let url = handle
                .elicit_url(
                    "u",
                    neutral::ElicitUrlParams::new("?", "https://example.com/consent"),
                )
                .await;
            assert_eq!(
                handle.can_elicit_url(),
                !refused(&url),
                "{caps} {:?}",
                url.err()
            );
            let sample = handle
                .create_message("s", neutral::CreateMessageParams::new(Vec::new(), 16))
                .await;
            assert_eq!(
                handle.can_create_message(),
                !refused(&sample),
                "{caps} {:?}",
                sample.err()
            );
            let roots = handle.list_roots("r").await;
            assert_eq!(handle.can_list_roots(), !refused(&roots), "{caps}");
            assert_eq!(
                handle.declares("sampling.tools"),
                caps.pointer("/sampling/tools").is_some(),
                "{caps}"
            );
        }
    }

    // On `2025-06-18` bare `elicitation` is a form promise; a `2025-11-25`
    // client that named only `url` made none.
    let url_only = ClientHandle::mrtr(
        Route::default(),
        Some(Arc::new(json!({ "elicitation": { "url": {} } }))),
        BTreeMap::new(),
        None,
        false,
    );
    assert!(!url_only.can_elicit());
    assert!(url_only.can_elicit_url());

    // No client behind the handle, nothing to ask.
    let none = ClientHandle::unavailable("no client");
    assert!(!none.can_elicit() && !none.can_elicit_url() && !none.declares("roots"));
}
