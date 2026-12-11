//! MRTR (SEP-2322) on the draft path: a handler's `ctx.client.elicit(…)`
//! becomes an `InputRequiredResult`, the client retries the SAME request with
//! `inputResponses` (+ echoed `requestState`), and the re-executed handler
//! completes — across `tools/call`, `prompts/get`, and `resources/read`.

use serde_json::{Value, json};
use tower::{Service, ServiceExt};
use turbomcp_core::{
    Implementation, JsonRpcMessage, JsonRpcRequest, McpError, McpRequest, McpResult,
};
use turbomcp_protocol::neutral;
use turbomcp_server::{
    CallToolContext, GetPromptContext, LegacySessionAdapter, ListPromptsContext,
    ListResourcesContext, ListToolsContext, McpServerCore, MethodRouter, ReadResourceContext,
    VersionDispatcher, WithPrompts, WithResources, WithTools,
};
use turbomcp_wire_check::Checked;

/// Every MRTR-capable handler elicits a `confirm` key before answering; the
/// tool additionally stores resume state and proves the retry sees it.
#[derive(Clone)]
struct Asker;

impl McpServerCore for Asker {
    fn server_info(&self) -> Implementation {
        Implementation::new("asker", "0.1.0")
    }
}

fn confirm_params() -> neutral::ElicitParams {
    neutral::ElicitParams::new(
        "Proceed?",
        json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } }),
    )
}

impl WithTools for Asker {
    async fn list_tools(
        &self,
        _ctx: &ListToolsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListToolsResult> {
        Ok(neutral::ListToolsResult::new(vec![
            neutral::Tool::new("guarded", serde_json::json!({"type":"object"})),
            neutral::Tool::new("pair", serde_json::json!({"type":"object"})),
            neutral::Tool::new("leak", serde_json::json!({"type":"object"})),
            neutral::Tool::new("hoard", serde_json::json!({"type":"object"})),
            neutral::Tool::new("wrapped", serde_json::json!({"type":"object"})),
            neutral::Tool::new("flaky", serde_json::json!({"type":"object"})),
            neutral::Tool::new("vanished", serde_json::json!({"type":"object"})),
        ]))
    }

    async fn call_tool(
        &self,
        ctx: &CallToolContext,
        params: neutral::CallToolParams,
    ) -> McpResult<neutral::CallToolResult> {
        match params.name.as_str() {
            // One elicitation + typed resume state.
            "guarded" => {
                // First execution: no state yet. Retry: state restored.
                let step: Option<u32> = ctx.client.load_state()?;
                if step.is_none() {
                    ctx.client.store_state(&42u32)?;
                }
                let outcome = ctx.client.elicit("confirm", confirm_params()).await?;
                // A retry carries the stored state; a same-pass completion
                // (response already present) ran with none.
                let state = step.map_or_else(|| "fresh".to_owned(), |s| s.to_string());
                Ok(neutral::CallToolResult::text(format!(
                    "action={:?} state={state}",
                    outcome.action
                )))
            }
            // Two inputs in one round trip (MR-4).
            "pair" => {
                let outcomes = ctx
                    .client
                    .elicit_all(vec![
                        ("first", confirm_params()),
                        ("second", confirm_params()),
                    ])
                    .await?;
                Ok(neutral::CallToolResult::text(format!(
                    "got {} answers",
                    outcomes.len()
                )))
            }
            // A handler that returns the abort sentinel by hand, having asked
            // for nothing — the misuse `finish_mrtr` has to catch.
            "leak" => Err(McpError::input_required()),
            // Stores more resume state than a `requestState` may carry, so the
            // failure lands at signing time, after the handler is done.
            "hoard" => {
                ctx.client.store_state(&"x".repeat(64 * 1024))?;
                ctx.client.elicit("confirm", confirm_params()).await?;
                Ok(neutral::CallToolResult::text("unreachable"))
            }
            // Adds context to the elicit error, as error-handling code does:
            // the abort must survive being wrapped.
            "wrapped" => {
                let outcome = ctx
                    .client
                    .elicit("confirm", confirm_params())
                    .await
                    .map_err(|e| McpError::internal(format!("while confirming: {e}")))?;
                Ok(neutral::CallToolResult::text(format!(
                    "{:?}",
                    outcome.action
                )))
            }
            // A hand-written tool that ran and failed.
            "flaky" => Err(McpError::tool_execution_failed("flaky", "upstream quota")),
            // Listed, but gone by the time the call lands (a dynamic
            // registry): the handler reports it missing.
            "vanished" => Err(McpError::tool_not_found("vanished")),
            other => Err(McpError::tool_not_found(other)),
        }
    }
}

impl WithPrompts for Asker {
    async fn list_prompts(
        &self,
        _ctx: &ListPromptsContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListPromptsResult> {
        Ok(neutral::ListPromptsResult::new(vec![]))
    }

    async fn get_prompt(
        &self,
        ctx: &GetPromptContext,
        _params: neutral::GetPromptParams,
    ) -> McpResult<neutral::GetPromptResult> {
        let outcome = ctx.client.elicit("confirm", confirm_params()).await?;
        Ok(neutral::GetPromptResult::new(vec![
            neutral::PromptMessage::user_text(format!("confirmed: {}", outcome.accepted())),
        ]))
    }
}

impl WithResources for Asker {
    async fn list_resources(
        &self,
        _ctx: &ListResourcesContext,
        _params: neutral::ListParams,
    ) -> McpResult<neutral::ListResourcesResult> {
        Ok(neutral::ListResourcesResult::new(vec![]))
    }

    async fn read_resource(
        &self,
        ctx: &ReadResourceContext,
        params: neutral::ReadResourceParams,
    ) -> McpResult<neutral::ReadResourceResult> {
        let _outcome = ctx.client.elicit("confirm", confirm_params()).await?;
        Ok(neutral::ReadResourceResult::text(params.uri, "secret"))
    }
}

fn dispatcher() -> Checked<VersionDispatcher<Asker>> {
    Checked::new(dispatcher_with(turbomcp_server::ServerConfig::new()))
}

fn dispatcher_with(config: turbomcp_server::ServerConfig) -> VersionDispatcher<Asker> {
    VersionDispatcher::with_config(
        Asker,
        MethodRouter::new()
            .with_tools()
            .with_prompts()
            .with_resources(),
        config,
    )
}

/// Draft `_meta` declaring the elicitation capability.
fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "mrtr-client", "version": "1" },
        "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} },
    })
}

/// A dispatcher past the `2025-11-25` handshake gate. Legacy requests carry a
/// session id, which only the adapter mints — the dispatcher rejects a legacy
/// capability request without one before it ever reaches dispatch.
async fn legacy_dispatcher() -> Checked<LegacySessionAdapter<VersionDispatcher<Asker>>> {
    let mut svc = Checked::new(LegacySessionAdapter::new(dispatcher_with(
        turbomcp_server::ServerConfig::new(),
    )));
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            0,
            "initialize",
            Some(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "elicitation": {} },
                "clientInfo": { "name": "legacy", "version": "1" },
            })),
        ),
    )
    .await;
    assert_eq!(out["protocolVersion"], "2025-11-25", "{out}");
    svc
}

fn accept() -> Value {
    json!({ "action": "accept", "content": { "ok": true } })
}

async fn call<S>(svc: &mut S, req: JsonRpcRequest) -> Value
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>>,
    S::Error: std::fmt::Debug,
{
    let out = svc
        .ready()
        .await
        .unwrap()
        .call(req.into())
        .await
        .unwrap()
        .expect("a response");
    let JsonRpcMessage::Response(r) = out else {
        panic!("expected response");
    };
    match (r.result, r.error) {
        (Some(result), None) => result,
        (_, Some(e)) => json!({ "error": { "code": e.code, "message": e.message } }),
        _ => panic!("empty response"),
    }
}

#[tokio::test]
async fn tool_elicit_round_trip_with_request_state() {
    let mut svc = dispatcher();

    // Round 1: the handler aborts with input_required + signed state.
    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "guarded", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(first["resultType"], "input_required");
    let request = &first["inputRequests"]["confirm"];
    assert_eq!(request["method"], "elicitation/create");
    assert_eq!(request["params"]["mode"], "form");
    assert_eq!(request["params"]["message"], "Proceed?");
    let state = first["requestState"]
        .as_str()
        .expect("stored state must ride requestState")
        .to_owned();

    // Round 2: retry with the response + echoed state → the real result.
    let second = call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "tools/call",
            Some(json!({
                "name": "guarded", "arguments": {}, "_meta": meta(),
                "inputResponses": { "confirm": accept() },
                "requestState": state,
            })),
        ),
    )
    .await;
    assert_eq!(second["resultType"], "complete");
    assert_eq!(second["content"][0]["text"], "action=Accept state=42");
}

#[tokio::test]
async fn elicit_all_collects_one_round_trip() {
    let mut svc = dispatcher();
    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "pair", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(first["resultType"], "input_required");
    let requests = first["inputRequests"].as_object().unwrap();
    assert_eq!(requests.len(), 2, "both inputs in ONE round trip");
    assert!(requests.contains_key("first") && requests.contains_key("second"));
    assert!(
        first.get("requestState").is_none(),
        "no state stored, none sent"
    );

    let second = call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "tools/call",
            Some(json!({
                "name": "pair", "arguments": {}, "_meta": meta(),
                "inputResponses": { "first": accept(), "second": accept() },
            })),
        ),
    )
    .await;
    assert_eq!(second["content"][0]["text"], "got 2 answers");
}

#[tokio::test]
async fn prompts_and_resources_support_mrtr_too() {
    let mut svc = dispatcher();

    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "prompts/get",
            Some(json!({ "name": "p", "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(first["resultType"], "input_required");
    let second = call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "prompts/get",
            Some(json!({
                "name": "p", "_meta": meta(),
                "inputResponses": { "confirm": accept() },
            })),
        ),
    )
    .await;
    assert_eq!(second["messages"][0]["content"]["text"], "confirmed: true");

    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            3,
            "resources/read",
            Some(json!({ "uri": "file://x", "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(first["resultType"], "input_required");
    let second = call(
        &mut svc,
        JsonRpcRequest::new(
            4,
            "resources/read",
            Some(json!({
                "uri": "file://x", "_meta": meta(),
                "inputResponses": { "confirm": accept() },
            })),
        ),
    )
    .await;
    assert_eq!(second["contents"][0]["text"], "secret");
}

#[tokio::test]
async fn tampered_request_state_is_rejected_before_the_handler_runs() {
    let mut svc = dispatcher();
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": "guarded", "arguments": {}, "_meta": meta(),
                "inputResponses": { "confirm": accept() },
                "requestState": "v1.Zm9yZ2Vk.Zm9yZ2Vk",
            })),
        ),
    )
    .await;
    assert_eq!(out["error"]["code"], -32602);
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("verification")
    );
}

#[tokio::test]
async fn undeclared_elicitation_capability_is_an_error_not_input_required() {
    let mut svc = dispatcher();
    // Same request, but the client declares NO capabilities.
    let bare_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "guarded", "arguments": {}, "_meta": bare_meta })),
        ),
    )
    .await;
    // SEP-2322: the server MUST NOT send input requests the client didn't
    // declare — the call fails as a tool error (the handler's `?` propagated
    // a real error, not the abort sentinel).
    assert!(
        out.get("resultType").is_none() || out["resultType"] != "input_required",
        "must not answer input_required to a non-elicitation client: {out}"
    );
}

/// The spec requires an `InputRequiredResult` to carry at least one of
/// `inputRequests` / `requestState`. A handler that returns the sentinel
/// without asking for anything would otherwise produce a turn the client can
/// only answer by retrying identically — an infinite loop between a
/// well-behaved client and a buggy server. It is reported as a server error
/// instead.
#[tokio::test]
async fn a_bare_input_required_sentinel_is_a_server_error() {
    let mut svc =
        dispatcher_with(turbomcp_server::ServerConfig::new().with_verbose_internal_errors());
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "leak", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(out["error"]["code"], -32603, "{out}");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no input requests"),
        "{out}"
    );
}

/// Resume state is capped and the cap is enforced when the turn is
/// assembled — after the handler has already returned. That has to surface as
/// a clean error naming the limit, not a panic or a turn with the state
/// silently dropped (which would loop: the retry would re-store and re-fail).
///
/// It is the server's configuration, not the client's mistake, so it is
/// `-32603` naming the setting; `-32602` told the client to fix a request it
/// could not change. And the limit is configurable, so the same handler fits.
#[tokio::test]
async fn an_oversized_resume_state_fails_the_turn_cleanly() {
    let hoard = || {
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "hoard", "arguments": {}, "_meta": meta() })),
        )
    };
    let mut tight = dispatcher_with(
        turbomcp_server::ServerConfig::new()
            .with_verbose_internal_errors()
            .with_request_state_limit(32 * 1024),
    );
    let out = call(&mut tight, hoard()).await;
    assert_eq!(out["error"]["code"], -32603, "{out}");
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("request_state_limit"),
        "{out}"
    );

    let mut default = dispatcher();
    let out = call(&mut default, hoard()).await;
    assert_eq!(
        out["resultType"], "input_required",
        "fits the default: {out}"
    );
}

/// MRTR is draft-only. On `2025-11-25` the same sentinel must come back as an
/// error, because a client on that version has no `input_required` resultType
/// — it would read the frame as a *successful* tool call and act on empty
/// content.
#[tokio::test]
async fn the_legacy_wire_never_answers_input_required() {
    let mut svc = legacy_dispatcher().await;
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "leak", "arguments": {} })),
        ),
    )
    .await;
    assert!(
        out.get("resultType").is_none(),
        "the legacy wire has no MRTR turn: {out}"
    );
    assert_eq!(out["error"]["code"], -32603, "{out}");
}

/// The legacy path delivers client interaction as *inline* bidirectional
/// requests, which need a server→client channel. A client that initialized but
/// never opened one (no `GET` stream) must get a transport error naming the
/// fix — the alternative is the handler blocking for the full two-minute bidi
/// timeout on a channel that will never exist.
#[tokio::test]
async fn a_legacy_elicit_with_no_server_to_client_channel_fails_fast() {
    let mut svc = legacy_dispatcher().await;
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "guarded", "arguments": {} })),
        ),
    )
    .await;
    let message = out["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("server→client channel"),
        "the message should name what is missing: {out}"
    );
}

#[tokio::test]
async fn decline_outcome_carries_no_content() {
    let mut svc = dispatcher();
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": "guarded", "arguments": {}, "_meta": meta(),
                "inputResponses": {
                    "confirm": { "action": "decline", "content": { "smuggled": true } }
                },
            })),
        ),
    )
    .await;
    // The response was already present, so the handler completed on this
    // pass; the parsed outcome is Decline (and its smuggled content was
    // dropped — non-accept outcomes carry none).
    assert_eq!(out["resultType"], "complete");
    let text = out["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("action=Decline"), "got: {out}");
}

#[tokio::test]
async fn continuation_cannot_move_to_another_tool_or_arguments() {
    let mut svc = dispatcher();
    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name":"guarded", "arguments":{}, "_meta":meta()
            })),
        ),
    )
    .await;
    let state = first["requestState"].as_str().expect("signed continuation");
    for (name, arguments) in [("pair", json!({})), ("guarded", json!({"changed":true}))] {
        let result = call(
            &mut svc,
            JsonRpcRequest::new(
                2,
                "tools/call",
                Some(json!({
                    "name":name, "arguments":arguments, "_meta":meta(),
                    "requestState":state, "inputResponses":{"confirm":accept()}
                })),
            ),
        )
        .await;
        assert_eq!(result["error"]["code"], -32602, "{result}");
    }
}

/// Wrapping the abort (`map_err` for context, `anyhow`, …) used to turn it
/// into an internal error, discarding the questions the handle had collected;
/// the tool could never succeed on the stateless wire.
#[tokio::test]
async fn a_wrapped_abort_still_asks_the_client() {
    let mut svc = dispatcher();
    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "wrapped", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(first["resultType"], "input_required", "{first}");
    assert_eq!(
        first["inputRequests"]["confirm"]["method"],
        "elicitation/create"
    );

    let second = call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "tools/call",
            Some(json!({
                "name": "wrapped", "arguments": {}, "_meta": meta(),
                "inputResponses": { "confirm": accept() },
            })),
        ),
    )
    .await;
    assert_eq!(second["content"][0]["text"], "Accept", "{second}");
}

/// A tool failure is a result the model reads, whether or not the tool was
/// written with `#[tool]`. A hand-written `call_tool` returning it sent a
/// JSON-RPC `-32603`.
#[tokio::test]
async fn a_hand_written_tool_failure_is_an_is_error_result() {
    let mut svc = dispatcher();
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "flaky", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(out["isError"], true, "{out}");
    assert_eq!(
        out["content"][0]["text"],
        "tool 'flaky' failed: upstream quota"
    );
}

/// Every revision lists an unknown tool under Invalid Params. `-32601` says
/// the server has no `tools/call` at all. (An unlisted name never reaches
/// the handler: the dispatcher refuses it first. This is a tool that was
/// listed and then went away.)
#[tokio::test]
async fn an_unknown_tool_from_a_handler_is_invalid_params() {
    let mut svc = dispatcher();
    let out = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "vanished", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(
        out["error"]["code"],
        turbomcp_core::codes::INVALID_PARAMS,
        "{out}"
    );
}

/// A retry whose arguments were re-encoded (`1` written back as `1.0`, keys
/// reordered) is still the same request. The binding sorted keys but kept
/// the number's spelling, so a client that parsed the arguments into typed
/// floats and re-serialized them failed verification on every retry, looping
/// on the same question. It is RFC 8785 canonical JSON now.
#[tokio::test]
async fn a_re_encoded_retry_is_still_the_same_request() {
    let mut svc = dispatcher();
    let first = call(
        &mut svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({
                "name": "guarded", "arguments": { "n": 1, "a": "x" }, "_meta": meta()
            })),
        ),
    )
    .await;
    let state = first["requestState"].as_str().expect("a continuation");
    let second = call(
        &mut svc,
        JsonRpcRequest::new(
            2,
            "tools/call",
            Some(json!({
                "name": "guarded", "arguments": { "a": "x", "n": 1.0 }, "_meta": meta(),
                "requestState": state, "inputResponses": { "confirm": accept() },
            })),
        ),
    )
    .await;
    assert_eq!(second["resultType"], "complete", "{second}");
}

/// Round 1 of `guarded`: the `requestState` its `InputRequiredResult` carries.
async fn guarded_state<S>(svc: &mut S) -> String
where
    S: Service<McpRequest, Response = Option<JsonRpcMessage>>,
    S::Error: std::fmt::Debug,
{
    let first = call(
        svc,
        JsonRpcRequest::new(
            1,
            "tools/call",
            Some(json!({ "name": "guarded", "arguments": {}, "_meta": meta() })),
        ),
    )
    .await;
    assert_eq!(first["resultType"], "input_required", "{first}");
    first["requestState"].as_str().expect("a state").to_owned()
}

/// The retry that answers `guarded`, carrying `state`.
fn guarded_retry(id: i64, state: &str) -> JsonRpcRequest {
    JsonRpcRequest::new(
        id,
        "tools/call",
        Some(json!({
            "name": "guarded", "arguments": {}, "_meta": meta(),
            "inputResponses": { "confirm": accept() },
            "requestState": state,
        })),
    )
}

/// By default a state is accepted as often as it comes back until it
/// expires, so a retry is idempotent: a client whose answer was lost (a
/// dropped connection), or whose call failed for a passing reason, retries
/// with the same state and keeps every answer its user gave. The sealer used
/// to spend the state as it opened it, before the handler ran, so that retry
/// was refused with `-32602`.
#[tokio::test]
async fn a_retry_may_carry_the_same_state_again() {
    let mut svc = dispatcher();
    let state = guarded_state(&mut svc).await;
    for id in 2..4 {
        let out = call(&mut svc, guarded_retry(id, &state)).await;
        assert_eq!(out["resultType"], "complete", "retry {id}: {out}");
        assert_eq!(out["content"][0]["text"], "action=Accept state=42");
    }
}

/// With a redeemer, a state is admitted once: the retry that carries it
/// again is refused as an invalid state is.
#[tokio::test]
async fn a_redeemer_admits_a_state_once() {
    let mut svc = Checked::new(dispatcher_with(
        turbomcp_server::ServerConfig::new().with_request_state_redeemer(std::sync::Arc::new(
            turbomcp_server::LocalRedeemer::new(),
        )),
    ));
    let state = guarded_state(&mut svc).await;
    let out = call(&mut svc, guarded_retry(2, &state)).await;
    assert_eq!(out["resultType"], "complete", "{out}");
    let again = call(&mut svc, guarded_retry(3, &state)).await;
    assert_eq!(again["error"]["code"], -32602, "{again}");
}

/// Concurrent retries carrying one state: exactly one is admitted. The
/// sealer's own check read and then wrote its record, so two retries racing
/// could both get through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_retries_with_one_state_are_admitted_once() {
    let svc = dispatcher_with(
        turbomcp_server::ServerConfig::new().with_request_state_redeemer(std::sync::Arc::new(
            turbomcp_server::LocalRedeemer::new(),
        )),
    );
    let state = guarded_state(&mut svc.clone()).await;
    let retries = (0..16).map(|id| {
        let mut svc = svc.clone();
        let retry = guarded_retry(100 + id, &state);
        tokio::spawn(async move { call(&mut svc, retry).await })
    });
    let outcomes = futures::future::join_all(retries).await;
    let complete = outcomes
        .into_iter()
        .map(Result::unwrap)
        .filter(|out| out["resultType"] == "complete")
        .count();
    assert_eq!(complete, 1);
}
